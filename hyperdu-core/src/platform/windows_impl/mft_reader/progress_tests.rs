mod progress_tests {
    use super::*;

    struct Reads {
        volume: MemVolume,
        calls: usize,
    }
    impl VolumeSource for Reads {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
            self.calls += 1;
            self.volume.read_at(offset, buf)
        }
    }

    fn fixture(records: usize) -> Reads {
        let users = (16..records)
            .map(|number| file_record(ROOT_RECORD, &format!("file-{number}"), 4096, 71, 1))
            .collect();
        let mut records = with_metadata_records(users, 1);
        let clusters = records.len().div_ceil(CLUSTER / RECORD) as u32;
        records[0][128] = 0x14;
        records[0][129..133].copy_from_slice(&clusters.to_le_bytes());
        records[0][133] = MFT_LCN as u8;
        records[0][134] = 0;
        Reads {
            volume: volume(records),
            calls: 0,
        }
    }

    #[test]
    fn initial_control_can_abort_before_any_record_read() {
        let mut reader = MftReader::open(fixture(2048)).unwrap();
        let calls = reader.source.calls;
        let mut notifications = Vec::new();
        assert!(reader
            .entries_with_control(|p| {
                notifications.push(p);
                false
            })
            .is_none());
        assert_eq!(notifications, [ReadProgress::default()]);
        assert_eq!(reader.source.calls, calls);
        assert!(!reader.is_complete());
    }

    #[test]
    fn cadence_reports_files_and_final_count_without_changing_entries() {
        let mut reader = MftReader::open(fixture(1024)).unwrap();
        let mut notifications = Vec::new();
        let entries = reader
            .entries_with_control(|p| {
                notifications.push(p);
                true
            })
            .unwrap();
        let expected = MftReader::open(fixture(1024)).unwrap().entries();
        assert_eq!(entries, expected);
        assert_eq!(
            notifications.iter().map(|p| p.records).collect::<Vec<_>>(),
            [0, 256, 512, 768, 1008]
        );
        assert_eq!(
            notifications.last().unwrap(),
            &ReadProgress {
                records: 1008,
                files: 1008,
                finished: true
            }
        );
        assert!(notifications[..4].iter().all(|p| !p.finished));
    }

    #[test]
    fn cancelling_at_cadence_stops_reads_and_discards_partial_entries() {
        let mut reader = MftReader::open(fixture(4096)).unwrap();
        let mut notifications = Vec::new();
        assert!(reader
            .entries_with_control(|p| {
                notifications.push(p);
                p.records < 256
            })
            .is_none());
        assert_eq!(notifications.len(), 2);
        assert_eq!(
            reader.source.calls, 3,
            "bootstrap plus one bounded window only"
        );
        assert!(!reader.is_complete());
        assert!(!notifications.last().unwrap().finished);
    }

    #[test]
    fn unresolved_mft_runs_never_start_a_user_record_read() {
        let mut source = fixture(32);
        let start = MFT_LCN as usize * CLUSTER;
        source.volume.0[start..start + RECORD]
            .copy_from_slice(&mft_record_with_extensions(8, &[99]));
        let mut reader = MftReader::open(source).unwrap();
        assert!(!reader.is_complete());
        let before = reader.source.calls;
        let entries = reader.entries_with_control(|p| {
            assert_eq!(p, ReadProgress::default());
            true
        });
        assert!(entries.unwrap().is_empty());
        assert_eq!(reader.source.calls, before);
    }

    #[test]
    fn required_failure_does_not_read_later_windows_or_report_completion() {
        let mut source = fixture(4096);
        // Fail after the first progress tick but still in the first 1 MiB window.
        let bad_record = 16 + 300;
        source.volume.0[MFT_LCN as usize * CLUSTER + bad_record * RECORD + RECORD - 2] ^= 1;
        let mut reader = MftReader::open(source).unwrap();
        let mut notifications = Vec::new();
        let prefix = reader
            .entries_with_control(|p| {
                notifications.push(p);
                true
            })
            .unwrap();
        assert_eq!(reader.source.calls, 3, "bootstrap and one window only");
        assert_eq!(prefix.len(), 300);
        assert!(!reader.is_complete());
        assert_eq!(notifications.len(), 2);
        assert_eq!(notifications[1].records, 256);
        assert!(notifications.iter().all(|p| !p.finished));
    }

    #[test]
    fn inactive_and_zero_slots_do_not_hide_later_files() {
        let records = vec![
            blank_record(0, 0),
            vec![0; RECORD],
            file_record(ROOT_RECORD, "after", 4096, 10, 1),
        ];
        let mut reader = MftReader::open(volume(with_metadata_records(records, 5))).unwrap();
        let entries = reader.entries();
        assert!(reader.is_complete());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "after");
    }

    #[test]
    fn final_file_count_excludes_directories_and_no_success_follows_corruption() {
        let valid = vec![
            dir_record(ROOT_RECORD, "dir"),
            file_record(ROOT_RECORD, "file", 4096, 1, 1),
        ];
        for corrupt in [false, true] {
            let mut records = valid.clone();
            if corrupt {
                records[1][RECORD - 2] ^= 1;
            }
            let mut reader = MftReader::open(volume(with_metadata_records(records, 5))).unwrap();
            let mut notifications = Vec::new();
            let entries = reader
                .entries_with_control(|p| {
                    notifications.push(p);
                    true
                })
                .unwrap();
            if corrupt {
                assert!(!reader.is_complete());
                assert!(notifications.iter().all(|p| !p.finished));
                assert_eq!(entries.len(), 1);
            } else {
                assert_eq!(
                    notifications.last().unwrap(),
                    &ReadProgress {
                        records: 4,
                        files: 1,
                        finished: true
                    }
                );
            }
        }
    }
}
