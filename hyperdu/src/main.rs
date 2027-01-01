use std::{
    fs::File,
    io::{BufWriter, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

mod index_cli;
mod mcp;
mod progress_view;

use anyhow::{Context, Result};
use clap::{ArgAction, CommandFactory, Parser, ValueEnum};
use humansize::{format_size, BINARY};

/// Set once stdout's reader has gone away, so the remaining lines are dropped
/// instead of retried one failing write at a time.
static STDOUT_CLOSED: AtomicBool = AtomicBool::new(false);

/// Whether a write failed because the process reading stdout closed the pipe.
///
/// Windows reports that as `ERROR_NO_DATA` (232) or `ERROR_BROKEN_PIPE` (109),
/// and std maps neither to `ErrorKind::BrokenPipe`. On Unix the kind is enough:
/// `EPIPE` is also raw OS error 32 there, which means something else on Windows.
fn is_closed_pipe(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::BrokenPipe
        || (cfg!(windows) && matches!(e.raw_os_error(), Some(232) | Some(109)))
}

/// Write one line to stdout, giving up quietly once its reader is gone.
///
/// `hyperdu … | head` closes the pipe partway through the listing. GNU du ends
/// quietly there, while `println!` panics on the write error — and that panic
/// also skipped the `--csv` / `--json` exports, which run after the listing.
pub(crate) fn print_line(args: std::fmt::Arguments<'_>) {
    if STDOUT_CLOSED.load(Ordering::Relaxed) {
        return;
    }
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    match writeln!(out, "{args}") {
        Ok(()) => {}
        Err(e) if is_closed_pipe(&e) => STDOUT_CLOSED.store(true, Ordering::Relaxed),
        // Anything else (a full disk behind `> file`) is a real failure and
        // keeps the pre-existing behaviour of `println!`.
        Err(e) => panic!("failed printing to stdout: {e}"),
    }
}

/// `println!` for result output: see [`print_line`].
macro_rules! outln {
    () => { $crate::print_line(std::format_args!("")) };
    ($($arg:tt)*) => { $crate::print_line(std::format_args!($($arg)*)) };
}

// Cross-platform filesystem stats (total/free) for a given path's volume.
//
// The platform `cfg` blocks this used to carry now live in
// `hyperdu_core::volume`, because the MCP server reports the same numbers and
// two copies of the same FFI would drift apart.
fn fs_total_free(path: &Path) -> Option<(u64, u64)> {
    hyperdu_core::volume::total_free(path)
}

fn write_json_report(writer: impl Write, rows: &[(PathBuf, hyperdu_core::Stat)]) -> Result<()> {
    let mut buffered = BufWriter::with_capacity(64 * 1024, writer);
    hyperdu_core::report::write_json(&mut buffered, rows)?;
    // Drop would silently discard errors writing the last buffer.
    buffered.flush()?;
    Ok(())
}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Debug)]
enum CompatArg {
    Hyperdu,
    Gnu,
    GnuStrict,
    PosixStrict,
}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Debug)]
enum TimeKindArg {
    Mtime,
    Atime,
    Ctime,
}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Debug)]
enum PerfArg {
    Turbo,
    Balanced,
    Strict,
}

/// CLI spelling of `hyperdu_core::IoProfile`.
#[derive(ValueEnum, Clone, Copy, Debug)]
enum IoProfileArg {
    Throughput,
    Balanced,
    Gentle,
}

impl From<IoProfileArg> for hyperdu_core::IoProfile {
    fn from(v: IoProfileArg) -> Self {
        match v {
            IoProfileArg::Throughput => hyperdu_core::IoProfile::Throughput,
            IoProfileArg::Balanced => hyperdu_core::IoProfile::Balanced,
            IoProfileArg::Gentle => hyperdu_core::IoProfile::Gentle,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "hyperdu",
    args_conflicts_with_subcommands = true,
    version,
    about = "HyperDU CLI - ultra-fast disk usage analyzer",
    long_about = "超高速なディスク使用量アナライザ HyperDU のCLI。\n\
    パラメータは --help で一覧表示できます。Windows では /help または /? でも同様に表示できます。",
    after_help = "Examples:\n\
      Scan current dir and show top 30\n\
        cargo run -p hyperdu --release -- . --top 30\n\
      Build CLI and GUI binaries\n\
        cargo build -p hyperdu --release\n\
        cargo build -p hyperdu-gui  --release --features mimalloc\n\
      Run GUI\n\
        cargo run -p hyperdu-gui --release\n\
      Print artifacts via helper script\n\
        bash scripts/dev/build_print.sh -p hyperdu --release\n\
      Fast scan profile (Turbo)\n\
        hyperdu --perf turbo <PATH>\n\
      GNU-compatible block reporting\n\
        hyperdu --compat gnu --apparent-size --block-size=1K <PATH>\n\
      Start the MCP server over stdio\n\
        hyperdu mcp\n\
      Scan a directory literally named mcp\n\
        hyperdu -- mcp (or hyperdu ./mcp)\n\
    "
)]
struct Args {
    #[command(subcommand)]
    command: Option<index_cli::Command>,

    /// Root directory(ies) to scan (du互換時は複数可; 省略時は".")
    #[arg(
        value_name = "ROOTS",
        long_help = "スキャン対象のルートディレクトリ（複数指定可）。\n\
        省略時はカレントディレクトリ '.' を使用します。\n\
        互換モードでは du と同じく深さ優先の後順で列挙します。\n\
        つまり子が親より先に出力され、ルート自身の行が最後になります。\n\
        兄弟の順序は du では列挙順（ファイルシステム依存）ですが、\n\
        HyperDU では再現性のためソート順に固定しています。\n\
        HyperDU標準出力モードでも全ルートを走査し、各ルートの集計と合計を表示します。"
    )]
    roots: Vec<PathBuf>,

    /// Show top N entries by physical size
    #[arg(
        long = "top",
        default_value_t = 30,
        long_help = "上位N件を物理サイズ降順で表示します（HyperDU標準出力時）。\n\
        du互換出力では全行を列挙します。\n\
        注: --apparent-size は上位判定には影響しません（上位判定は常に物理サイズ）。"
    )]
    top: usize,

    /// Comma-separated exclude substrings (e.g. .git,node_modules,target)
    #[arg(
        long,
        long_help = "カンマ区切りの部分一致フィルタ。名前に指定文字列を含むファイル/ディレクトリを除外します。\n\
    既定では何も除外しません（du と同じ集計になります）。\n\
    部分一致である点に注意してください。--exclude .git は .github にも一致します。\n\
    例: --exclude .git,node_modules,target"
    )]
    exclude: Option<String>,
    /// Read exclude patterns from file(s), one per line
    #[arg(
        long = "exclude-from",
        long_help = "1行に1パターンを記載した除外パターンファイルを読み込みます。\n\
    行頭接頭辞で種別を指定: 're:' は正規表現、'glob:' はglob、それ以外は部分一致として扱います。\n\
    例: re:^\\.cache$, glob:**/build/**"
    )]
    exclude_from: Vec<PathBuf>,

    /// Print directories at most N levels below each operand; 0 prints only the
    /// operand. Omit for unlimited. Totals are always complete.
    ///
    /// Held as the raw string so the value can be parsed the way GNU du parses
    /// it (see `parse_max_depth`) and rejected with du's diagnostic rather than
    /// clap's. `allow_hyphen_values` is what lets `-d -1` reach that path
    /// instead of being read as an unknown flag.
    #[arg(
        short = 'd',
        long = "max-depth",
        value_name = "N",
        allow_hyphen_values = true,
        // GNU takes the last occurrence silently; clap's default is to reject
        // the second one. uutils regressed into exactly that error.
        overrides_with = "max_depth",
        conflicts_with = "prune_depth",
        long_help = "出力する深さの上限。ルート（コマンドラインで指定したパス）が 0 です。\n\
    GNU du の -d / --max-depth と同じ意味で、「どこまで表示するか」だけを決めます。\n\
    走査は常に最下層まで行うため、表示された各行の合計値は完全なままです。\n\
    0 はルート行のみ（du の -d 0 = --summarize と同じ）。\n\
    1 はルート直下まで、2 はその子まで…と続きます。\n\
    無制限にしたい場合はこのオプション自体を省略してください（du と同じく、\n\
    「無制限」を表す値はありません）。\n\
    値は du と同じ規則で解釈します: 先頭 0 は8進、0x は16進、先頭の + と\n\
    空白は許容、それ以外の余分な文字があれば不正値として終了コード 1 で\n\
    失敗します。\n\
    走査自体を浅く打ち切って速度を稼ぎたい場合は --prune-depth を使います。"
    )]
    max_depth: Option<String>,

    /// Stop walking past this depth. Omit for unlimited. Truncates totals.
    ///
    /// HyperDU-only; du has no flag that truncates the scan. Deliberately has
    /// no "0 means unlimited" magic value -- that convention on `--max-depth`
    /// is what made a pruned scan of a 894 GB volume report 74 GB.
    #[arg(
        long = "prune-depth",
        value_name = "N",
        long_help = "走査を打ち切る深さ。省略時は無制限。\n\
    --max-depth と違い、これは走査そのものを止めるため、\n\
    打ち切った下にあるものは合計値からも消えます。\n\
    つまり表示される数値は実際の使用量より小さくなります。\n\
    巨大なボリュームの概形を短時間で掴みたいときだけ使ってください。\n\
    正しい合計が必要な場合は --max-depth を使います。\n\
    これは HyperDU 独自のオプションで、du に対応するものはありません。"
    )]
    prune_depth: Option<u32>,

    /// Minimum file size to include in bytes
    #[arg(
        long = "min-file-size",
        default_value_t = 0,
        long_help = "このバイト数未満のファイルは集計から除外します。0は無効。"
    )]
    min_file_size: u64,

    /// Follow symlinks/junctions (use with caution)
    #[arg(
        long = "follow-links",
        action = ArgAction::SetTrue,
        long_help = "シンボリックリンク/ジャンクションに追従します（既定は追従しない）。\n\
    互換出力モードではループ検知を有効化しますが、使用は自己責任でお願いします。"
    )]
    follow_links: bool,
    /// Do not cross filesystem boundaries (mount points)
    #[arg(
        short = 'x',
        long = "one-file-system",
        action = ArgAction::SetTrue,
        long_help = "異なるファイルシステム（マウントポイント）を横断しないようにします。"
    )]
    one_file_system: bool,

    /// Use logical size only (skip physical size queries where possible)
    #[arg(
        long = "logical-only",
        action = ArgAction::SetTrue,
        long_help = "論理サイズのみを使用します。可能な限り物理サイズ取得をスキップするため高速になります。"
    )]
    logical_only: bool,

    /// Approximate file sizes (e.g., 4KiB for regular files) to avoid statx when logical-only
    #[cfg_attr(all(unix, not(target_os = "macos")), arg(
        long = "approximate",
        action = ArgAction::SetTrue,
        long_help = "概算サイズを使用します（例: 通常ファイルは4KiB相当とみなすなど）。\n\
    compute_physical=false（--logical-onlyや--perf turbo等）時に有効です。"
    ))]
    #[cfg_attr(not(all(unix, not(target_os = "macos"))), arg(skip))]
    approximate: bool,

    /// Read the NTFS $MFT directly (Windows, volume root, administrator)
    #[cfg_attr(all(windows, target_env = "msvc"), arg(
        long = "mft",
        action = ArgAction::SetTrue,
        long_help = "【実験的】通常の列挙との集計差が確認されており、完全一致は保証しません。\n\
    Windows MSVCビルドでNTFSの$MFTを直接読み、ボリューム全体を走査します。\n\
    管理者権限とボリュームのルート（例: C:\\）が必要です。\n\
    利用条件を満たさない場合や、ボリュームの読取・解析を完了できない場合は通常の列挙へ切り替わります。\n\
    除外・深さ制限・最小サイズ・リンク追従・ハードリンク別計上・概算・共有重複排除キャッシュなど、\n\
    MFTで扱えない設定がある場合も、指定条件を維持する通常の列挙へ切り替わります。"
    ))]
    #[cfg_attr(not(all(windows, target_env = "msvc")), arg(skip))]
    mft: bool,

    /// Worker count (default: available CPUs * 4, clamped to 4..=32)
    #[arg(
        long,
        long_help = "要求スレッド数。省略時は利用可能CPU数の4倍を4〜32に制限します（CPU数取得失敗時は16）。\n\
    filesystem自動設定により調整される場合があります。明示指定はその推奨値より優先しますが、gentleでは最大2です。"
    )]
    threads: Option<usize>,

    /// Write CSV to path
    #[arg(
        long,
        long_help = "CSVを指定パスに出力します（HyperDU標準出力時）。列: path, logical, physical, files"
    )]
    csv: Option<PathBuf>,

    /// Write JSON to path
    #[arg(
        long,
        long_help = "JSONを指定パスに出力します（HyperDU標準出力時）。配列要素に各エントリの統計を出力。"
    )]
    json: Option<PathBuf>,

    /// Classify files by type: basic or deep
    #[arg(
        long = "classify",
        value_name = "MODE",
        long_help = "ファイル種別の分類を実施します: basic|deep。deepは先頭バイトによるMIME推定を行い、若干低速です。"
    )]
    classify: Option<String>,

    /// Write classification JSON report to path
    #[arg(
        long = "class-report",
        value_name = "PATH",
        long_help = "分類結果をJSONへ出力します（--classify 指定時）。"
    )]
    class_report: Option<PathBuf>,

    /// Write classification CSV report to path
    #[arg(
        long = "class-report-csv",
        value_name = "PATH",
        long_help = "分類結果をCSVへ出力します（--classify 指定時）。列: kind, key, files, bytes"
    )]
    class_report_csv: Option<PathBuf>,

    /// Show progress on stderr (automatic for an interactive terminal)
    #[arg(
        long,
        action = ArgAction::SetTrue,
        long_help = "スキャン開始時に処理中表示を出し、件数・一部のサンプルパスをstderrへ定期表示します。\n\
    stderrが端末の場合は自動で有効です。リダイレクト時も表示するには --progress を指定します。"
    )]
    progress: bool,
    /// Progress emission frequency (files). Default 256 while progress is shown, else 8192
    #[arg(
        long = "progress-every",
        value_name = "N",
        long_help = "進捗表示の頻度（ファイル件数）。既定は進捗表示中が256、それ以外は8192。小さい値にすると低速FSでも無反応に見えにくくなります。"
    )]
    progress_every: Option<u64>,

    /// Verbose output: also auto-save reports to default filenames
    #[arg(
        long = "verbose",
        short = 'v',
        action = ArgAction::SetTrue,
        long_help = "冗長モード。進捗/ログを詳細化し、JSON/CSV/分類レポートを既定ファイル名でカレントディレクトリ直下に自動出力します（hyperdu-report.json, hyperdu-report.csv, class-report.json, class-report.csv）。"
    )]
    verbose: bool,

    /// How hard the scan is allowed to hit the storage device
    #[arg(
        long = "io-profile",
        value_enum,
        long_help = "ストレージへの負荷レベルを選びます。\n\
    throughput: 最大スループットを狙い、Linux x86_64では先読みを既定で有効にします。\n\
    balanced (既定): 先読みは既定で無効。通常の並列度を使用します。\n\
    gentle: ワーカー数の上限を2に抑え、先読みを既定で無効にします。\n\
    ワーカー数は要求スレッド数・filesystem自動設定にも依存し、gentleでは最大2です。\n\
    先読みの設定はLinux x86_64で有効な明示指定で上書きできます。サイズを概算する設定ではありません。"
    )]
    io_profile: Option<IoProfileArg>,

    /// Split large directories every N entries (overrides env HYPERDU_DIR_YIELD_EVERY)
    #[cfg_attr(
        all(unix, not(target_os = "macos")),
        arg(
            long = "dir-yield-every",
            value_name = "N",
            long_help = "巨大ディレクトリをN件ごとに分割スケジュールします。環境変数HYPERDU_DIR_YIELD_EVERYを上書きします。"
        )
    )]
    #[cfg_attr(not(all(unix, not(target_os = "macos"))), arg(skip))]
    dir_yield_every: Option<usize>,

    /// Linux: force prefetch advise (posix_fadvise/readahead) on or off
    #[cfg_attr(all(target_os = "linux", target_arch = "x86_64"), arg(
        long = "prefetch",
        num_args = 0..=1,
        default_missing_value = "true",
        long_help = "Linuxでposix_fadvise/readaheadヒントを強制的に有効/無効にします。--io-profile の既定を上書きします（--prefetch=false で先読みを止められます）。"
    ))]
    #[cfg_attr(not(all(target_os = "linux", target_arch = "x86_64")), arg(skip))]
    prefetch: Option<bool>,

    /// Linux: pin worker threads to CPUs (sets HYPERDU_PIN_THREADS=1)
    #[cfg_attr(target_os = "linux", arg(
        long = "pin-threads",
        action = ArgAction::SetTrue,
        long_help = "ワーカースレッドをCPUにピン固定します（Linux）。HYPERDU_PIN_THREADS=1 相当。"
    ))]
    #[cfg_attr(not(target_os = "linux"), arg(skip))]
    #[cfg(target_os = "linux")]
    pin_threads: bool,

    /// Windows: force the NtQueryDirectoryFile path (default on MSVC builds; HYPERDU_WIN_USE_NTQUERY=0 selects FindFirstFileExW)
    #[cfg_attr(all(windows, target_env = "msvc"), arg(
        long = "win-ntquery",
        action = ArgAction::SetTrue,
        long_help = "WindowsでNtQueryDirectoryFileベースの列挙経路を明示的に有効化します（MSVCビルドでは既定で有効）。\n\
    物理サイズとファイルIDを列挙結果から直接取得するため、ファイル毎の追加システムコールが不要です。\n\
    無効化して FindFirstFileExW 経路に切り替えるには環境変数 HYPERDU_WIN_USE_NTQUERY=0 を設定します。"
    ))]
    #[cfg_attr(not(all(windows, target_env = "msvc")), arg(skip))]
    #[cfg(all(windows, target_env = "msvc"))]
    win_ntquery: bool,

    /// Disable filesystem auto strategy (sets HYPERDU_FS_AUTO=0)
    #[arg(
        long = "no-fs-auto",
        action = ArgAction::SetTrue,
        long_help = "ファイルシステム自動最適化を無効化します（HYPERDU_FS_AUTO=0 相当）。"
    )]
    no_fs_auto: bool,

    /// macOS: getattrlistbulk buffer size in KiB (overrides env HYPERDU_GALB_BUF_KB)
    #[cfg_attr(
        target_os = "macos",
        arg(
            long = "galb-buf-kb",
            value_name = "KiB",
            long_help = "macOSのgetattrlistbulkバッファサイズ（KiB）。環境変数HYPERDU_GALB_BUF_KBを上書きします。"
        )
    )]
    #[cfg_attr(not(target_os = "macos"), arg(skip))]
    #[cfg(target_os = "macos")]
    galb_buf_kb: Option<usize>,

    /// Compatibility mode: hyperdu (default), gnu, gnu-strict, posix-strict
    #[arg(
        long = "compat",
        value_enum,
        default_value_t = CompatArg::Hyperdu,
        long_help = "互換モードを選択。\n\
    hyperdu: 高機能な既定出力（トップ一覧+サマリ）\n\
    gnu: GNU duに近い出力（互換重視の基本設定）\n\
    gnu-strict: GNU形式の出力（ハードリンク重複排除・エラー出力。完全互換ではありません）\n\
    posix-strict: 512-byte単位の出力（POSIX du完全互換ではありません）"
    )]
    compat: CompatArg,

    /// Override block size used for du-like output (e.g., 512, 1024, 1K, 1M)
    #[arg(
        long = "block-size",
        long_help = "du互換出力のブロックサイズを上書き（例: 512, 1024, 1K, 1M）。\n\
    --si併用でK/M/Gは10進（1000の累乗）として扱います。"
    )]
    block_size: Option<String>,

    /// Count hardlinks as separate files (GNU du defaultは重複排除)
    /// 明示指定がない場合はプロファイル既定値を維持します（例: --perf turbo では既定で有効）。
    #[arg(
        long = "count-links",
        action = ArgAction::SetTrue,
        long_help = "ハードリンクを別ファイルとして数えます（GNU duの既定は重複排除）。\n\
    明示指定がない場合はプロファイル既定値を維持します（例: --perf turbo では既定で有効）。"
    )]
    count_links: Option<bool>,
    /// Print apparent size (logical size). When set, physical size is not computed to save work
    #[arg(
        long = "apparent-size",
        action = ArgAction::SetTrue,
        long_help = "見かけのサイズ（論理サイズ）を出力に使用します。\n\
    du互換出力ではブロック数計算に論理サイズを用い、物理サイズの取得を省略します。"
    )]
    apparent_size: bool,
    /// Use SI units (K=1000, M=1000^2, G=1000^3) for -k/-m/-g and --block-size suffixes
    #[arg(
        long = "si",
        action = ArgAction::SetTrue,
        long_help = "-k/-m/-g と --block-size の接尾辞K/M/Gを10進（1000の累乗）として扱います。既定は2進（1024の累乗）。"
    )]
    si: bool,
    /// Equivalent to --apparent-size --block-size=1 (GNU du -b)
    #[arg(
        short = 'b',
        action = ArgAction::SetTrue,
        long_help = "--apparent-size --block-size=1 と同義（GNU du の -b と同じく見かけのサイズをバイト単位で出力）。"
    )]
    bytes: bool,
    /// Set block-size=1K (1024 or 1000 with --si)
    #[arg(
        short = 'k',
        action = ArgAction::SetTrue,
        long_help = "--block-size=1K と同義（1024、--si併用で1000）。"
    )]
    kib: bool,
    /// Set block-size=1M (1024^2 or 1000^2 with --si)
    #[arg(
        short = 'm',
        action = ArgAction::SetTrue,
        long_help = "--block-size=1M と同義（1024^2、--si併用で1000^2）。"
    )]
    mib: bool,
    /// Set block-size=1G (1024^3 or 1000^3 with --si)
    #[arg(
        short = 'g',
        action = ArgAction::SetTrue,
        long_help = "--block-size=1G と同義（1024^3、--si併用で1000^3）。"
    )]
    gib: bool,

    /// Print time column (default: mtime). Use --time-kind to choose
    #[cfg_attr(feature = "time-format", arg(
        long = "time",
        action = ArgAction::SetTrue,
        long_help = "時刻列を出力に追加します（既定はmtime）。--time-kind と併用可。du互換出力で有効。"
    ))]
    #[cfg_attr(not(feature = "time-format"), arg(skip))]
    time: bool,
    /// Time kind for --time: mtime, atime, ctime
    #[cfg_attr(
        feature = "time-format",
        arg(
            long = "time-kind",
            value_enum,
            long_help = "--time で出力する時刻の種類: mtime, atime, ctime。"
        )
    )]
    #[cfg_attr(not(feature = "time-format"), arg(skip))]
    time_kind: Option<TimeKindArg>,
    /// Time style: iso, long-iso, full-iso (default: iso)
    #[cfg_attr(
        feature = "time-format",
        arg(
            long = "time-style",
            long_help = "時刻のフォーマット: iso, long-iso, full-iso または '+<strftimeパターン>'。"
        )
    )]
    #[cfg_attr(not(feature = "time-format"), arg(skip))]
    time_style: Option<String>,

    /// Performance profile: turbo (fastest), balanced (default), strict (max compatibility)
    #[arg(
        long = "perf",
        value_enum,
        default_value_t = PerfArg::Balanced,
        long_help = "性能プロファイルを選択。\n\
    turbo: 最速。論理サイズのみ（物理計算オフ）/ハードリンク重複排除なし。\n\
            サイズは正確です。\n\
    balanced: 既定（バランス重視）。\n\
    strict: 互換性最優先（du互換を厳格化/ハードリンク重複排除/エラー出力など）。"
    )]
    perf: PerfArg,
}

#[derive(Debug, Clone)]
struct AppConfig {
    auto_parallel: bool,
    heuristics_mode: String,
    prefer_inner_rayon: bool,
    win_allow_handle: bool,
    win_handle_sample_every: u64,
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            auto_parallel: false,
            heuristics_mode: "auto".into(),
            prefer_inner_rayon: false,
            win_allow_handle: false,
            win_handle_sample_every: 64,
        }
    }
}

/// Read the optional config file next to the executable.
///
/// Absent or unreadable means "use the defaults", silently. Every run used to
/// `exists()` the path and then, when it was missing, write the defaults back
/// out and print a line about it. Beside a system-installed binary that
/// directory is not writable, so the attempt failed on every single run — and
/// still printed. The read alone is enough; `read_to_string` already reports a
/// missing file, so the extra `exists()` stat is gone too.
fn load_config() -> AppConfig {
    let dir = exe_dir().unwrap_or_else(|| PathBuf::from("."));
    let path = dir.join("hyperdu-config.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return AppConfig::default();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        eprintln!("config は不正な JSON のため無視します: {}", path.display());
        return AppConfig::default();
    };
    let d = AppConfig::default();
    let get_bool = |k: &str, def: bool| v.get(k).and_then(|x| x.as_bool()).unwrap_or(def);
    let get_u64 = |k: &str, def: u64| v.get(k).and_then(|x| x.as_u64()).unwrap_or(def);
    AppConfig {
        auto_parallel: get_bool("auto_parallel", d.auto_parallel),
        heuristics_mode: v
            .get("heuristics_mode")
            .and_then(|x| x.as_str())
            .map(str::to_owned)
            .unwrap_or(d.heuristics_mode),
        prefer_inner_rayon: get_bool("prefer_inner_rayon", d.prefer_inner_rayon),
        win_allow_handle: get_bool("win_allow_handle", d.win_allow_handle),
        win_handle_sample_every: get_u64("win_handle_sample_every", d.win_handle_sample_every),
    }
}

fn run_mcp() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to initialize the MCP runtime")?;
    runtime.block_on(mcp::run())
}

fn main() -> Result<()> {
    env_logger::init();
    #[cfg(feature = "debug-eyre")]
    {
        let _ = color_eyre::install();
    }
    // Windows系の慣習的なヘルプエイリアスに対応（/help, /?）。
    // 早期判定してヘルプを表示して終了します。
    if std::env::args().any(|a| a == "/help" || a == "/?") {
        let mut cmd = Args::command();
        cmd.print_help()?;
        outln!();
        return Ok(());
    }
    // Usage errors exit 1, not clap's 2.
    //
    // Less about matching du than about the binary agreeing with itself: a bad
    // `--max-depth` already exits 1 through `exit_invalid_max_depth`, so
    // leaving clap's 2 in place meant two argument mistakes in the same run
    // reported two different statuses. `--help` and `--version` are not errors
    // and keep 0.
    let mut args = match Args::try_parse() {
        Ok(args) => args,
        Err(err) => {
            let _ = err.print();
            std::process::exit(match err.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => 0,
                _ => 1,
            });
        }
    };
    if let Some(command) = args.command.take() {
        return match command {
            index_cli::Command::Index(command) => index_cli::run(command),
            index_cli::Command::Mcp => run_mcp(),
        };
    }
    // GNU du: -b is equivalent to --apparent-size --block-size=1
    if args.bytes {
        args.apparent_size = true;
    }
    // Resolved once, before any scanning: du rejects a bad depth before it
    // touches the filesystem, and so should this.
    //
    // `None` is unlimited. That is not a default we picked -- du has no token
    // for "unlimited", only the absence of the flag, so any in-band sentinel
    // would collide with a value du gives another meaning to. `Some(0)` in
    // particular is du's `--summarize`: the operand row and nothing else.
    let max_depth: Option<u64> = args
        .max_depth
        .as_deref()
        .map(|raw| parse_max_depth(raw).unwrap_or_else(|| exit_invalid_max_depth(raw)));
    let cfg = load_config();

    let mut exclude_contains: Vec<String> = args
        .exclude
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut exclude_regex: Vec<String> = Vec::new();
    let mut exclude_glob: Vec<String> = Vec::new();
    for f in &args.exclude_from {
        if let Ok(text) = std::fs::read_to_string(f) {
            for line in text.lines() {
                let s = line.trim();
                if s.is_empty() || s.starts_with('#') {
                    continue;
                }
                if let Some(rest) = s.strip_prefix("re:") {
                    exclude_regex.push(rest.trim().to_string());
                } else if let Some(rest) = s.strip_prefix("glob:") {
                    exclude_glob.push(rest.trim().to_string());
                } else {
                    exclude_contains.push(s.to_string());
                }
            }
        }
    }

    // Deliberately more workers than cores: see hyperdu_core::default_threads.
    let threads = args.threads.unwrap_or_else(hyperdu_core::default_threads);

    let mut opt = hyperdu_core::OptionsBuilder::new()
        .with_exclude_contains(exclude_contains)
        .with_exclude_regex(exclude_regex)
        .with_exclude_glob(exclude_glob)
        .prune_depth(args.prune_depth.unwrap_or(0))
        .min_file_size(args.min_file_size)
        .follow_links(args.follow_links)
        .threads(threads)
        .with_performance(hyperdu_core::PerformanceConfig {
            prefer_inner_rayon: Some(cfg.prefer_inner_rayon),
            io_profile: args.io_profile.map(Into::into),
            prefetch: args.prefetch,
            ..Default::default()
        })
        .with_windows(hyperdu_core::WindowsConfig {
            win_allow_handle: Some(cfg.win_allow_handle),
            win_handle_sample_every: Some(cfg.win_handle_sample_every),
        })
        .build();

    // Graceful cancel: Ctrl-C updates opt.cancel; report once
    {
        let cancel = opt.cancel.clone();
        let notified = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let notified2 = notified.clone();
        let _ = ctrlc::set_handler(move || {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            if !notified2.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!("signal: cancelling… 現在までの集計を出力します");
            }
        });
    }
    // Apply performance profile (maps to existing flags)
    match args.perf {
        PerfArg::Turbo => {
            // Fastest, but still answering the question that was asked.
            //
            // This used to set `approximate_sizes`, which charges every file a
            // flat 4KiB. Measured against `du -sxb` that is wrong by -95% on
            // /var/lib and +149% on /etc -- and the sign is not consistent, so
            // a caller cannot correct for it. "Fast" is a request for a quicker
            // answer, not for a different one, so the guess is opt-in via
            // --approximate rather than implied here. See #29.
            opt.compute_physical = false;
            opt.count_hardlinks = true; // do not dedupe
        }
        PerfArg::Balanced => {
            // keep defaults (current behavior)
        }
        PerfArg::Strict => {
            // full compatibility target
            opt.compat_mode = match args.compat {
                CompatArg::Hyperdu | CompatArg::Gnu => hyperdu_core::CompatMode::GnuStrict,
                CompatArg::GnuStrict => hyperdu_core::CompatMode::GnuStrict,
                CompatArg::PosixStrict => hyperdu_core::CompatMode::PosixStrict,
            };
            opt.count_hardlinks = false; // dedupe
        }
    }
    #[cfg(target_os = "linux")]
    {
        if args.pin_threads {
            std::env::set_var("HYPERDU_PIN_THREADS", "1");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(kb) = args.galb_buf_kb {
            std::env::set_var("HYPERDU_GALB_BUF_KB", kb.to_string());
        }
    }
    #[cfg(all(windows, target_env = "msvc"))]
    {
        if args.win_ntquery {
            std::env::set_var("HYPERDU_WIN_USE_NTQUERY", "1");
        }
    }
    if args.no_fs_auto {
        std::env::set_var("HYPERDU_FS_AUTO", "0");
    }
    // Map compat flag
    // Preserve stricter compat selected by `--perf strict`.
    let perf_is_strict = matches!(args.perf, PerfArg::Strict);
    if !perf_is_strict {
        opt.compat_mode = match args.compat {
            CompatArg::Hyperdu => hyperdu_core::CompatMode::HyperDU,
            CompatArg::Gnu => hyperdu_core::CompatMode::GnuBasic,
            CompatArg::GnuStrict => hyperdu_core::CompatMode::GnuStrict,
            CompatArg::PosixStrict => hyperdu_core::CompatMode::PosixStrict,
        };
    }
    // Whether this run may narrate itself on stderr.
    //
    // du writes nothing to stderr on a successful run, and anything piping our
    // du-shaped output has no reason to expect otherwise. So in the compat
    // modes the tuning banner, the auto-progress lines and the build-feature
    // note stay quiet unless explicitly asked for. Warnings that mean the
    // NUMBERS are not what the caller assumes -- unreadable directories, a
    // pruned scan, an approximated size -- are not covered by this and still
    // print.
    //
    // Read from `opt.compat_mode`, not `args.compat`: `--perf strict` above
    // selects a compat mode of its own, so a run with no `--compat` at all can
    // still be emitting du-format output.
    //
    // This gates the PRINTING only. `--no-fs-auto` / `HYPERDU_FS_AUTO=0` would
    // also silence the banner, but they do it by skipping filesystem detection
    // altogether, which throws away the tuning the banner is reporting -- a
    // real scan-speed cost paid for a cosmetic fix.
    let chatty = matches!(opt.compat_mode, hyperdu_core::CompatMode::HyperDU);
    // Hardlink behavior
    // Keep performance profile's default unless user explicitly passed --count-links
    if let Some(true) = args.count_links {
        opt.count_hardlinks = true;
    }
    if !opt.count_hardlinks && !matches!(opt.compat_mode, hyperdu_core::CompatMode::HyperDU) {
        opt.inode_cache = Some(std::sync::Arc::new(dashmap::DashMap::with_capacity(1024)));
    }
    // Error reporter for compat modes (stderr)
    if !matches!(opt.compat_mode, hyperdu_core::CompatMode::HyperDU) {
        opt.error_report = Some(std::sync::Arc::new(|msg: &str| eprintln!("{msg}")));
    }
    // Apparent size: avoid computing physical size to minimize work
    if !matches!(opt.compat_mode, hyperdu_core::CompatMode::HyperDU) && args.apparent_size {
        opt.compute_physical = false;
    }
    if args.logical_only {
        opt.compute_physical = false;
    }
    if args.approximate {
        opt.approximate_sizes = true;
    }
    // Placed after every path that can set the flag, so `--perf turbo` -- which
    // enables it without the user typing --approximate -- is caught too.
    //
    // Measured against `du -sxb`: +149% on /etc, -95% on /var/lib. The sign is
    // not even consistent, so a caller cannot correct for it. Saying so costs
    // one line on stderr and stops the totals being read as facts. See #29.
    if opt.approximate_sizes {
        eprintln!(
            "warning: 概算モードが有効です。全ファイルを 4KiB とみなすため、\n\
             \x20        合計は実測で -95%〜+149% 外れます（誤差の向きも一定しません）。\n\
             \x20        正確な値が要る場合はこのモードを外してください。"
        );
    }
    opt.use_mft = args.mft;
    opt.one_file_system = args.one_file_system;
    if args.follow_links && !matches!(opt.compat_mode, hyperdu_core::CompatMode::HyperDU) {
        opt.visited_bloom = Some(std::sync::Arc::new(hyperdu_core::Bloom::with_bits(1 << 20)));
        opt.visited_dirs = Some(std::sync::Arc::new(dashmap::DashMap::with_capacity(1024)));
    }

    if let Some(n) = args.dir_yield_every {
        opt.dir_yield_every
            .store(n, std::sync::atomic::Ordering::Relaxed);
    }
    // `--progress` is the explicit ask and always wins; the terminal heuristic
    // only applies where stderr is ours to narrate.
    let print_progress = args.progress || (chatty && std::io::stderr().is_terminal());
    // Shown progress wants a count that moves between redraws; at 8192 it
    // jumped in visible steps and sat at 0 for the first moments. A tick is an
    // atomic max and one short string, so 256 costs the scan nothing measurable.
    opt.progress_every = args
        .progress_every
        .unwrap_or(if print_progress { 256 } else { 8192 });
    // Whether `--mft` could apply to this path at all. Elevation and the
    // filesystem type are checked in the core, which is where the fallback
    // lives; this only catches the case the user can see and fix themselves.
    fn looks_like_volume_root(p: &std::path::Path) -> bool {
        #[cfg(windows)]
        {
            use std::path::{Component, Prefix};
            let mut c = p.components();
            let is_disk = matches!(
                c.next(),
                Some(Component::Prefix(pre))
                    if matches!(pre.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            );
            is_disk && matches!(c.next(), Some(Component::RootDir)) && c.next().is_none()
        }
        #[cfg(not(windows))]
        {
            let _ = p;
            false
        }
    }

    // Roots: if none provided, use current directory
    let roots: Vec<PathBuf> = if args.roots.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        args.roots.clone()
    };

    // Falling back silently would let someone believe they had measured the
    // volume the fast way when they had not. The scan is still correct, so this
    // is a warning rather than an error.
    if args.mft && !roots.iter().any(|r| looks_like_volume_root(r)) {
        eprintln!(
            "warning: --mft はボリュームのルート（例: C:\\）にのみ適用されます。\n\
             \x20        指定された対象では通常の列挙で走査します。"
        );
    }

    // Quick Win: Minimal FS detection to improve defaults on DrvFS/Network FS
    #[cfg(target_os = "linux")]
    {
        if std::env::var("HYPERDU_FS_AUTO").ok().as_deref() != Some("0") {
            if let Some(root0) = roots.first() {
                if let Some(rep) = hyperdu_core::fs_strategy::detect_and_apply(root0, &mut opt) {
                    // Apply optional suggestions at CLI level (respect user overrides)
                    if args.threads.is_none() {
                        if let Some(t) = rep.recommended_threads {
                            // clamp to [1, cpu]
                            let cpu = std::thread::available_parallelism()
                                .map(|n| n.get())
                                .unwrap_or(4);
                            let t = t.clamp(1, cpu);
                            opt.threads = t;
                        }
                    }
                    // Emit detailed report
                    let mut meta = vec![
                        format!("fs='{}'", rep.fs_type),
                        format!("strategy='{}'", rep.strategy),
                        format!("reason='{}'", rep.reason),
                    ];
                    if let Some(t) = rep.recommended_threads {
                        meta.push(format!("threads_reco={t}"));
                    }
                    if rep.recommend_logical_only {
                        meta.push("hint=logical-only".into());
                    }
                    if !rep.changes.is_empty() {
                        meta.push(format!("changes=[{}]", rep.changes.join(",")));
                    }
                    // Detection and tuning ran regardless; only the report is
                    // withheld, so a compat run keeps the speed and loses the
                    // narration.
                    if chatty {
                        eprintln!("fs-auto: {} for '{}'", meta.join(" "), root0.display());
                    }
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        if chatty && std::env::var("HYPERDU_FS_AUTO").ok().as_deref() != Some("0") {
            if let Some(root0) = roots.first() {
                // Diagnostics go to stderr so du-compatible stdout stays parsable.
                eprintln!(
                    "fs-auto: fs='unknown' strategy='generic' reason='platform=non-linux' for '{}'",
                    root0.display()
                );
            }
        }
    }
    // Truncated totals are only defensible when the caller cannot miss that
    // they are truncated. stderr, so du-compatible stdout stays parsable.
    if opt.prune_depth > 0 {
        eprintln!(
            "warning: --prune-depth {d} stops the scan at depth {d}, so the sizes below are \
             partial and will read smaller than the real usage. Use --max-depth {d} for the \
             same shortened output with complete totals.",
            d = opt.prune_depth
        );
    }

    // Started after the warnings above so the in-place status sits below them.
    let view = print_progress
        .then(|| progress_view::ProgressView::start(&roots, std::io::stderr().is_terminal()));
    if let Some(v) = &view {
        opt.progress_counters = Some(v.counters());
        let s = v.shared();
        opt.progress_callback = Some(Arc::new(move |n| s.update(n)));
        let s = v.shared();
        opt.progress_sample_callback =
            Some(Arc::new(move |p: &hyperdu_core::ProgressSample<'_>| {
                s.sample(p.path, p.logical)
            }));
        // Errors printed mid-scan would otherwise land inside the status lines.
        if let Some(report) = opt.error_report.take() {
            let s = v.shared();
            opt.error_report = Some(Arc::new(move |msg: &str| s.hold(|| report(msg))));
        }
    }

    let mut total_dt = std::time::Duration::from_secs(0);
    let mut exit_code = 0i32;

    if matches!(opt.compat_mode, hyperdu_core::CompatMode::HyperDU) {
        let root = roots.first().expect("at least one root").clone();
        let t0 = std::time::Instant::now();
        // Every root is scanned, and roots on different devices are scanned at
        // the same time. Reporting only the first was surprising for the very
        // case multiple roots exist for: comparing two drives.
        let mut map: hyperdu_core::StatMap = Default::default();
        let mut total_stat = hyperdu_core::Stat::default();
        let mut root_totals: Vec<(PathBuf, hyperdu_core::Stat)> = Vec::new();
        for (r, res) in hyperdu_core::scan_roots(&roots, &opt) {
            let m = res?;
            let s = *m.get(&r).unwrap_or(&hyperdu_core::Stat::default());
            total_stat.logical += s.logical;
            total_stat.physical += s.physical;
            total_stat.files += s.files;
            root_totals.push((r, s));
            // Paths are absolute, so two roots cannot collide unless one
            // contains the other, in which case the inner one's entries are
            // identical and overwriting is correct.
            if map.is_empty() {
                // Keep the scan's allocation and hashes for the common single root.
                map = m;
            } else {
                map.extend(m);
            }
        }
        let dt = t0.elapsed();
        total_dt += dt;
        if let Some(v) = &view {
            v.shared().record_total(total_stat.files);
        }
        drop(view);
        let dirs_scanned = map.len();
        // `--max-depth` trims the listing below. `total_stat` and `dirs_scanned`
        // are already summed and stay whole, which is the point: the `Total:`
        // line sits right above a `Disk: used=...` read from the filesystem.
        let exporting = args.csv.is_some() || args.json.is_some() || args.verbose;
        let v = if !exporting && args.top == 0 {
            // No ranked rows are consumed. In top_by_physical, zero would
            // instead request an unlimited sort of every directory.
            drop(map);
            Vec::new()
        } else {
            if max_depth.is_some() {
                map.retain(|p, _| within_display_depth(p, &roots, max_depth));
            }
            // File exports include every visible row, even with --top 0.
            hyperdu_core::top_by_physical(map, if exporting { 0 } else { args.top })
        };

        outln!("Top {} under {} (physical desc):", args.top, root.display());
        for (i, (p, s)) in v.iter().take(args.top).enumerate() {
            outln!(
                "{:>3}. {:<} | phys={} | log={} | files={}",
                i + 1,
                p.display(),
                format_size(s.physical, BINARY),
                format_size(s.logical, BINARY),
                s.files
            );
        }
        outln!();
        outln!("Summary:");
        if root_totals.len() == 1 {
            outln!("  Root: {}", root.display());
        } else {
            outln!("  Roots: {} (別デバイスは並列に走査)", root_totals.len());
            for (r, s) in &root_totals {
                outln!(
                    "    {} | phys={} | log={} | files={}",
                    r.display(),
                    format_size(s.physical, BINARY),
                    format_size(s.logical, BINARY),
                    s.files
                );
            }
        }
        outln!("  Elapsed: {:.3}s", dt.as_secs_f64());
        // The profile may cap the worker count; report what actually runs.
        outln!("  Threads: {}", hyperdu_core::effective_threads(&opt));
        // Print the active exclusions. They change the totals, so a comparison
        // against du that does not account for them is not a fair one.
        if opt.exclude_contains.is_empty()
            && opt.exclude_regex.is_empty()
            && opt.exclude_glob.is_empty()
        {
            outln!("  Excludes: (none)");
        } else {
            let mut parts: Vec<String> = Vec::new();
            if !opt.exclude_contains.is_empty() {
                parts.push(format!("contains[{}]", opt.exclude_contains.join(",")));
            }
            if !opt.exclude_regex.is_empty() {
                parts.push(format!("regex[{}]", opt.exclude_regex.join(",")));
            }
            if !opt.exclude_glob.is_empty() {
                parts.push(format!("glob[{}]", opt.exclude_glob.join(",")));
            }
            outln!("  Excludes: {}", parts.join(" "));
        }
        outln!("  Follow links: {}", args.follow_links);
        outln!(
            "  Total: files={} | phys={} | log={} | dirs={}",
            total_stat.files,
            format_size(total_stat.physical, BINARY),
            format_size(total_stat.logical, BINARY),
            dirs_scanned
        );

        // Disk/Volume usage (best-effort)
        if let Some((vol_total, vol_free)) = fs_total_free(&root) {
            let used = vol_total.saturating_sub(vol_free);
            let pct: f64 = if vol_total > 0 {
                (used as f64) * 100.0 / (vol_total as f64)
            } else {
                0.0
            };
            outln!(
                "  Disk: total={} | used={} | free={} | usage={:.1}%",
                format_size(vol_total, BINARY),
                format_size(used, BINARY),
                format_size(vol_free, BINARY),
                pct
            );
        }

        // CSV / JSON exports (auto-save on --verbose)
        let auto_json = args.verbose.then(|| PathBuf::from("hyperdu-report.json"));
        let auto_csv = args.verbose.then(|| PathBuf::from("hyperdu-report.csv"));
        if let Some(csv_path) = args.csv.as_ref().or(auto_csv.as_ref()) {
            hyperdu_core::report::write_csv(File::create(csv_path)?, &v)?;
            outln!("wrote CSV: {}", csv_path.display());
        }
        if let Some(json_path) = args.json.as_ref().or(auto_json.as_ref()) {
            write_json_report(File::create(json_path)?, &v)?;
            outln!("wrote JSON: {}", json_path.display());
        }
        // Optional classification after scan
        if let Some(mode) = &args.classify {
            let cmode = match mode.as_str() {
                "deep" => hyperdu_core::classify::ClassifyMode::Deep,
                _ => hyperdu_core::classify::ClassifyMode::Basic,
            };
            let class_stats = hyperdu_core::classify::classify_directory(&root, &opt, cmode);
            outln!(
                "classify: categories={} extensions={} top_entries={}",
                class_stats.by_category.len(),
                class_stats.by_extension.len(),
                class_stats.top_consumers.len()
            );
            let auto_cjson = args.verbose.then(|| PathBuf::from("class-report.json"));
            let auto_ccsv = args.verbose.then(|| PathBuf::from("class-report.csv"));
            if let Some(p) = args.class_report.as_ref().or(auto_cjson.as_ref()) {
                hyperdu_core::report::save_classification_json(p, &class_stats)?;
                outln!("wrote class-report: {}", p.display());
            }
            if let Some(p) = args.class_report_csv.as_ref().or(auto_ccsv.as_ref()) {
                let mut wtr = csv::Writer::from_path(p)?;
                wtr.write_record(["kind", "key", "files", "bytes"])?;
                for (k, v) in class_stats.by_category.iter() {
                    wtr.write_record(["category", k, &v.files.to_string(), &v.bytes.to_string()])?;
                }
                for (k, v) in class_stats.by_extension.iter() {
                    wtr.write_record(["extension", k, &v.files.to_string(), &v.bytes.to_string()])?;
                }
                wtr.flush()?;
                outln!("wrote class-report-csv: {}", p.display());
            }
        }
        Ok(())
    } else {
        // du-like output: blocks<TAB>path, children before parents
        let bs = if args.bytes {
            1
        } else if args.kib {
            if args.si {
                1000
            } else {
                1024
            }
        } else if args.mib {
            if args.si {
                1000 * 1000
            } else {
                1024 * 1024
            }
        } else if args.gib {
            if args.si {
                1000 * 1000 * 1000
            } else {
                1024 * 1024 * 1024
            }
        } else if let Some(bs) = &args.block_size {
            // Falling back to 1024 here printed 1 KiB blocks under a status of
            // 0, so `--block-size=xzy` was answered with numbers that looked
            // fine and were in the wrong unit. A typo has to fail, not round
            // to a plausible default. Zero is rejected for the same reason du
            // rejects it, and because it reaches a division by zero below.
            match parse_block_size_with_si(bs, args.si) {
                // `exit` skips destructors; close the status lines first.
                Some(0) | None => {
                    drop(view);
                    exit_invalid_block_size(bs)
                }
                Some(n) => n,
            }
        } else if std::env::var_os("POSIXLY_CORRECT").is_some()
            || matches!(opt.compat_mode, hyperdu_core::CompatMode::PosixStrict)
        {
            512
        } else {
            1024
        };
        // optional time output
        let print_time = args.time || args.time_kind.is_some();
        let time_kind = args.time_kind.unwrap_or(TimeKindArg::Mtime);
        let time_style = args.time_style.as_deref().unwrap_or("iso");
        // Heuristics mode from config
        opt.heuristics_mode = match cfg.heuristics_mode.as_str() {
            "outer" => hyperdu_core::HeuristicsMode::OuterOnly,
            "inner" => hyperdu_core::HeuristicsMode::InnerOnly,
            _ => hyperdu_core::HeuristicsMode::Auto,
        };

        let print_row = |path: &Path, stat: &hyperdu_core::Stat| {
            let bytes = if args.apparent_size {
                stat.logical
            } else {
                stat.physical
            };
            let blocks = div_ceil(bytes, bs as u64);
            if print_time {
                outln!(
                    "{}\t{}\t{}",
                    blocks,
                    format_time(path, time_kind, time_style),
                    path.display()
                );
            } else {
                outln!("{}\t{}", blocks, path.display());
            }
        };

        #[cfg(feature = "rayon-par")]
        if cfg.auto_parallel {
            let t0 = std::time::Instant::now();
            // auto_parallel_scan dispatches OuterOnly to parallel_scan as well.
            let merged = hyperdu_core::auto_parallel_scan(roots.clone(), &opt)?;
            total_dt += t0.elapsed();
            if let Some(v) = &view {
                let files = roots.iter().filter_map(|r| merged.get(r)).map(|s| s.files);
                v.shared().record_total(files.sum());
            }
            drop(view);
            for root in &roots {
                let rows = merged.iter().filter(|(p, _)| p.starts_with(root));
                for (p, s) in compat_rows(rows, &roots, max_depth) {
                    print_row(p, s);
                }
            }
            return Ok(());
        }
        #[cfg(not(feature = "rayon-par"))]
        {
            if cfg.auto_parallel && chatty {
                eprintln!(
                    "note: built without 'rayon-par' feature; falling back to sequential scan"
                );
            }
        }

        let mut scanned_files = 0u64;
        for root in &roots {
            let t0 = std::time::Instant::now();
            let scan = if max_depth == Some(0) && roots.len() == 1 {
                hyperdu_core::scan_directory_total(root, &opt).map(|total| {
                    let files = total.map_or(0, |s| s.files);
                    let rows = total.into_iter().map(|stat| (root.clone(), stat));
                    (files, compat_rows(rows, &roots, max_depth))
                })
            } else {
                hyperdu_core::scan_directory(root, &opt).map(|map| {
                    // Nested operands can be hidden by the first operand's depth.
                    // Progress still counts every file from the unfiltered root.
                    let files = map.get(root).map_or(0, |s| s.files);
                    (files, compat_rows(map.into_iter(), &roots, max_depth))
                })
            };
            match scan {
                Ok((root_files, entries)) => {
                    let print = || {
                        for (p, s) in entries {
                            print_row(&p, &s);
                        }
                    };
                    match &view {
                        Some(v) => {
                            v.shared().hold(print);
                            v.shared().root_done(root_files);
                            scanned_files += root_files;
                        }
                        None => print(),
                    }
                }
                Err(e) => {
                    let report = || eprintln!("{}: {}", root.display(), e);
                    match &view {
                        Some(v) => v.shared().hold(report),
                        None => report(),
                    }
                    exit_code = 1;
                }
            }
            total_dt += t0.elapsed();
        }
        if let (Some(v), 0) = (&view, exit_code) {
            v.shared().record_total(scanned_files);
        }
        // `exit` below skips destructors, which would leave the status lines up.
        drop(view);
        let errn = opt.error_count.load(std::sync::atomic::Ordering::Relaxed);
        if errn > 0 || exit_code != 0 {
            std::process::exit(1);
        }
        Ok(())
    }
}

#[allow(dead_code)]
fn parse_block_size(s: &str) -> Option<u64> {
    let sl = s.trim().to_ascii_lowercase();
    let (num, mul) = if sl.ends_with('k') {
        (&sl[..sl.len() - 1], 1024u64)
    } else if sl.ends_with('m') {
        (&sl[..sl.len() - 1], 1024u64 * 1024)
    } else if sl.ends_with('g') {
        (&sl[..sl.len() - 1], 1024u64 * 1024 * 1024)
    } else {
        (sl.as_str(), 1u64)
    };
    num.parse::<u64>().ok().map(|n| n.saturating_mul(mul))
}

#[inline(always)]
fn div_ceil(n: u64, d: u64) -> u64 {
    n.div_ceil(d)
}

/// Filter already rolled-up totals before sorting. A single-root scan can move
/// its rows out of the map, while a merged scan borrows them across operands.
fn compat_rows<P: AsRef<Path>, S>(
    rows: impl Iterator<Item = (P, S)>,
    roots: &[PathBuf],
    max_depth: Option<u64>,
) -> Vec<(P, S)> {
    // Keep the exact preallocation for an unrestricted single-root scan.
    let capacity = if max_depth.is_none() {
        rows.size_hint().0
    } else {
        0
    };
    let mut visible = Vec::with_capacity(capacity);
    visible.extend(rows.filter(|(p, _)| {
        let path = p.as_ref();
        !path.as_os_str().is_empty() && within_display_depth(path, roots, max_depth)
    }));
    #[cfg(unix)]
    {
        let offset = shared_separator(visible.iter().map(|(p, _)| p.as_ref()));
        if offset != 0 {
            visible.sort_unstable_by(|a, b| {
                post_order_cmp(
                    sort_suffix(a.0.as_ref(), offset),
                    sort_suffix(b.0.as_ref(), offset),
                )
            });
            return visible;
        }
    }
    visible.sort_unstable_by(|a, b| post_order_cmp(a.0.as_ref(), b.0.as_ref()));
    visible
}

/// Skip the shared part of a Unix path once per listing instead of
/// decoding the same components on every comparison. Keep the last
/// common slash so `.` inside the path never becomes a leading `.`.
#[cfg(unix)]
fn shared_separator<'a>(mut paths: impl Iterator<Item = &'a Path>) -> usize {
    use std::os::unix::ffi::OsStrExt;

    let mut prefix = paths.next().map_or(&[][..], |p| p.as_os_str().as_bytes());
    for path in paths {
        let bytes = path.as_os_str().as_bytes();
        if !bytes.starts_with(prefix) {
            let len = bytes.iter().zip(prefix).take_while(|(a, b)| a == b).count();
            prefix = &prefix[..len];
            if prefix.len() < 2 {
                return 0;
            }
        }
    }
    prefix.iter().rposition(|&b| b == b'/').unwrap_or(0)
}

#[cfg(unix)]
fn sort_suffix(path: &Path, offset: usize) -> &Path {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    Path::new(OsStr::from_bytes(&path.as_os_str().as_bytes()[offset..]))
}

/// Whether `--max-depth` lets this row be printed.
///
/// The scan always runs to the bottom, so this only shortens the report --
/// every row it does print carries a complete total. That is the whole
/// difference between this and `--prune-depth`, and the reason GNU du can
/// answer `du -d 1` with the same numbers as `du`.
///
/// Depth counts path components below the root, so the root itself is 0.
/// `None` means unlimited; `Some(0)` displays only the operand, like du's `-d 0`.
///
/// A path under several roots (nested roots on one command line) takes the
/// depth relative to the first containing operand in command-line order.
fn within_display_depth(path: &Path, roots: &[PathBuf], max_depth: Option<u64>) -> bool {
    let Some(limit) = max_depth else {
        return true;
    };
    // Even a one-byte component needs a byte of the path. This also
    // covers limits too wide for usize on 32-bit targets.
    if limit >= path.as_os_str().len() as u64 {
        return true;
    }
    roots
        .iter()
        // First operand in command-line order, not the closest one. du walks
        // operands left to right and skips what it has already counted, so the
        // leftmost operand containing a path is the one that path is measured
        // from. Taking the minimum over all roots instead let
        // `--max-depth 1 root root/a` print `root/a/a1`, which is two levels
        // below the operand that owns it.
        .find_map(|root| path.strip_prefix(root).ok())
        // A component at index `limit` already puts this path too deep.
        // Stop there, even if a scan reached many more levels.
        .is_none_or(|rel| rel.components().nth(limit as usize).is_none())
}

/// Orders rows the way du lays a tree out: every child before its parent, so
/// the operand's own row comes last.
///
/// That shape is load-bearing -- `du <dir> | tail -1` is how people read a
/// total off du -- and HyperDU used to invert it by sorting paths ascending,
/// which puts the operand first.
///
/// Siblings stay in sorted order rather than the enumeration order du actually
/// emits. du's sibling order is whatever the filesystem hands back (hash order
/// on ext4, a name-ordered B-tree on NTFS), so it is not a behaviour to copy so
/// much as an artefact to avoid inheriting -- and carrying enumeration order
/// through a parallel scan would cost the speed HyperDU exists for. Sorted
/// siblings are deterministic, which readdir order is not.
///
/// Compares component by component, never raw bytes: `!` (0x21) and `.` (0x2E)
/// both sort below `/` (0x2F), so a byte-wise comparison would interleave
/// `a!.txt` and `a.txt` with the contents of a sibling directory `a`.
fn post_order_cmp(a: &Path, b: &Path) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut ac = a.components();
    let mut bc = b.components();
    loop {
        return match (ac.next(), bc.next()) {
            (Some(x), Some(y)) => match x.cmp(&y) {
                Ordering::Equal => continue,
                differs => differs,
            },
            // `a` ran out, so it is an ancestor of `b`: the deeper row prints
            // first. This single case is the whole difference from the plain
            // path ordering, which is already component-wise.
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (None, None) => Ordering::Equal,
        };
    }
}

/// GNU du's grammar for a `-d` value: `xstrtoumax` with base 0.
///
/// Deliberately not `str::parse::<u64>()`. du accepts values Rust's parser
/// rejects and reads others differently -- `-d 010` is depth **8**, not 10 --
/// so "same parameter, same behaviour" has to start at the parser. `None` means
/// du would call this an invalid depth.
fn parse_max_depth(raw: &str) -> Option<u64> {
    let s = raw.trim_start_matches([' ', '\t', '\n', '\r', '\u{b}', '\u{c}']);
    let s = s.strip_prefix('+').unwrap_or(s);
    let (digits, radix) = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => (hex, 16),
        // A lone "0" is decimal zero, not an empty octal literal.
        None if s.len() > 1 && s.starts_with('0') => (&s[1..], 8),
        None => (s, 10),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    // Overflow past u64::MAX is the only ceiling du has; 8.32 accepts
    // UINTMAX_MAX itself and treats it as unlimited in practice.
    u64::from_str_radix(digits, radix).ok()
}

/// The name this binary was invoked as, which is what GNU prefixes diagnostics
/// with -- the same du binary installed as `gnudu` says `gnudu: ...`.
fn program_name() -> String {
    std::env::args_os()
        .next()
        .map(PathBuf::from)
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "hyperdu".to_owned())
}

/// True when the messages locale is the C/POSIX one, which decides whether du
/// quotes with U+2018/U+2019 or with ASCII apostrophes.
fn posix_messages_locale() -> bool {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        match std::env::var(key) {
            Ok(v) if v.is_empty() => continue,
            Ok(v) => return v == "C" || v == "POSIX" || v.starts_with("C."),
            Err(_) => continue,
        }
    }
    // No locale set at all is the C locale.
    true
}

/// du's response to a bad `-d` value, down to the quote characters and the
/// exit status.
///
/// Exit 1, not clap's 2: du reserves nothing for usage errors, and a script
/// branching on the status has to see what it would see from du. The offending
/// value takes curly quotes in a UTF-8 locale and ASCII ones under `LC_ALL=C`,
/// while the quotes around the `--help` hint are always ASCII -- that asymmetry
/// is GNU's, not a slip.
fn exit_invalid_max_depth(raw: &str) -> ! {
    let prog = program_name();
    let (open, close) = if posix_messages_locale() {
        ('\'', '\'')
    } else {
        ('\u{2018}', '\u{2019}')
    };
    eprintln!("{prog}: invalid maximum depth {open}{raw}{close}");
    eprintln!("Try '{prog} --help' for more information.");
    std::process::exit(1)
}

/// du's response to a bad `--block-size`.
///
/// Plain ASCII quotes, and no `--help` hint: that is what `du --block-size=xyz`
/// actually prints on 8.32, and it is not the same shape as the depth error
/// above. GNU quotes these two messages differently; following one rule for
/// both would be wrong for one of them.
fn exit_invalid_block_size(raw: &str) -> ! {
    eprintln!(
        "{prog}: invalid --block-size argument '{raw}'",
        prog = program_name()
    );
    std::process::exit(1)
}

fn parse_block_size_with_si(s: &str, si: bool) -> Option<u64> {
    let sl = s.trim().to_ascii_lowercase();
    let (num, mul) = if sl.ends_with('k') {
        (&sl[..sl.len() - 1], if si { 1000 } else { 1024 })
    } else if sl.ends_with('m') {
        (
            &sl[..sl.len() - 1],
            if si { 1000 * 1000 } else { 1024 * 1024 },
        )
    } else if sl.ends_with('g') {
        (
            &sl[..sl.len() - 1],
            if si {
                1000 * 1000 * 1000
            } else {
                1024 * 1024 * 1024
            },
        )
    } else {
        (sl.as_str(), 1u64)
    };
    num.parse::<u64>().ok().map(|n| n.saturating_mul(mul))
}

/// Formats in UTC. Unknown `+` directives are printed as written, like strftime in glibc.
#[cfg(feature = "time-format")]
fn format_epoch(secs: i64, style: &str) -> String {
    use jiff::{fmt::strtime, Timestamp};
    let time = Timestamp::from_second(secs).unwrap_or(Timestamp::UNIX_EPOCH);
    let pattern = match style {
        "full-iso" => "%Y-%m-%d %H:%M:%S",
        s if s.starts_with('+') => &s[1..],
        _ => "%Y-%m-%d %H:%M",
    };
    let config = strtime::Config::new()
        .custom(strtime::PosixCustom::new())
        .lenient(true);
    strtime::BrokenDownTime::from(time)
        .to_string_with_config(&config, pattern)
        .unwrap_or_else(|_| String::from("-"))
}

#[cfg(feature = "time-format")]
fn format_time(p: &std::path::Path, when: TimeKindArg, style: &str) -> String {
    // Only called when user explicitly requested --time; keep it minimal
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(md) = std::fs::symlink_metadata(p) {
            let (secs, _nsec) = match when {
                TimeKindArg::Mtime => (md.mtime(), md.mtime_nsec()),
                TimeKindArg::Atime => (md.atime(), md.atime_nsec()),
                TimeKindArg::Ctime => (md.ctime(), md.ctime_nsec()),
            };
            return format_epoch(secs, style);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if let Ok(md) = std::fs::symlink_metadata(p) {
            let t100 = match when {
                TimeKindArg::Mtime => md.last_write_time(),
                TimeKindArg::Atime => md.last_access_time(),
                TimeKindArg::Ctime => md.creation_time(),
            };
            // FILETIME epoch (1601) to Unix epoch (1970)
            let secs = ((t100 / 10_000_000) as i64) - 11644473600i64;
            return format_epoch(secs, style);
        }
    }
    String::from("-")
}

#[cfg(all(test, feature = "time-format"))]
mod time_format_tests {
    use super::format_epoch;

    #[test]
    fn styles_and_strftime_directives_are_rendered_in_utc() {
        for (style, expected) in [
            ("iso", "2024-02-29 08:05"),
            ("long-iso", "2024-02-29 08:05"),
            ("full-iso", "2024-02-29 08:05:09"),
            ("+%Y/%m/%d %j", "2024/02/29 060"),
            ("+%c", "Thu Feb 29 08:05:09 2024"),
            ("+%x %r", "02/29/24 08:05:09 AM"),
            ("+%s%%", "1709193909%"),
            ("+%J", "%J"),
        ] {
            assert_eq!(format_epoch(1_709_193_909, style), expected, "{style}");
        }
        assert_eq!(format_epoch(-1, "full-iso"), "1969-12-31 23:59:59");
    }
}

#[cfg(not(feature = "time-format"))]
fn format_time(_p: &std::path::Path, _when: TimeKindArg, _style: &str) -> String {
    String::from("-")
}

// fs detection moved to hyperdu-core::fs_strategy

#[cfg(test)]
mod display_depth_tests {
    use super::*;

    fn roots() -> Vec<PathBuf> {
        vec![PathBuf::from("/r")]
    }

    #[test]
    fn compat_filters_before_sorting_for_both_owned_and_borrowed_rows() {
        use std::cell::Cell;

        struct CheckedPath {
            path: PathBuf,
            visits: Cell<usize>,
        }
        impl AsRef<Path> for CheckedPath {
            fn as_ref(&self) -> &Path {
                self.visits.set(self.visits.get() + 1);
                &self.path
            }
        }
        let roots = [PathBuf::from("/r"), PathBuf::from("/r/a")];
        let rows = ["/r", "/r/b", "/r/a/hidden", "/r/a", ""].map(|path| {
            (
                CheckedPath {
                    path: path.into(),
                    visits: Cell::new(0),
                },
                path,
            )
        });
        let borrowed = compat_rows(rows.iter().map(|(p, s)| (p, s)), &roots, Some(1));
        let expected = ["/r/a", "/r/b", "/r"];
        assert_eq!(
            borrowed.into_iter().map(|(_, s)| *s).collect::<Vec<_>>(),
            expected
        );
        // A hidden row is examined once by the filter, never by the comparator.
        assert_eq!(rows[2].0.visits.get(), 1);
        assert_eq!(rows[4].0.visits.get(), 1);
        let owned = compat_rows(rows.into_iter(), &roots, Some(1));
        assert_eq!(
            owned.into_iter().map(|(_, s)| s).collect::<Vec<_>>(),
            expected
        );
    }

    #[cfg(unix)]
    #[test]
    fn shared_prefix_preserves_component_order_and_non_utf8_paths() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let mut paths = vec![
            Path::new("/work/tree/a.txt"),
            Path::new("/work/tree/a/b"),
            Path::new("/work/tree/a!"),
            Path::new("/work/tree/a"),
            Path::new("/work/tree"),
            Path::new("/work/./tree/z/../leaf"),
            Path::new(OsStr::from_bytes(b"/work/tree/\xff")),
        ];
        assert_eq!(shared_separator(paths.iter().copied()), "/work".len());
        for extra in ["/work/tree//x", "/elsewhere", "relative"] {
            paths.push(Path::new(extra));
            let mut expected = paths.clone();
            expected.sort_unstable_by(|a, b| post_order_cmp(a, b));
            let rows = compat_rows(paths.iter().map(|&p| (p, ())), &[], None);
            assert_eq!(
                rows.into_iter().map(|(p, _)| p).collect::<Vec<_>>(),
                expected
            );
        }
    }

    /// Absence of the flag, not a value, is how du spells unlimited.
    #[test]
    fn none_prints_everything() {
        assert!(within_display_depth(Path::new("/r/a/b/c"), &roots(), None));
    }

    /// `du -d 0` is `--summarize`: the operand row and nothing under it.
    #[test]
    fn zero_prints_the_operand_row_only() {
        assert!(within_display_depth(Path::new("/r"), &roots(), Some(0)));
        assert!(!within_display_depth(Path::new("/r/a"), &roots(), Some(0)));
    }

    #[test]
    fn the_operand_is_depth_zero_so_it_always_prints() {
        assert!(within_display_depth(Path::new("/r"), &roots(), Some(1)));
    }

    #[test]
    fn children_print_at_one_and_grandchildren_do_not() {
        assert!(within_display_depth(Path::new("/r/a"), &roots(), Some(1)));
        assert!(!within_display_depth(
            Path::new("/r/a/b"),
            &roots(),
            Some(1)
        ));
    }

    /// du walks operands left to right and skips what it already counted, so
    /// the LEFTMOST operand containing a path owns it -- `/r` here, which puts
    /// `/r/a/b` two levels down and out of a `-d 1` listing.
    #[test]
    fn the_leftmost_operand_owns_the_row() {
        let roots = vec![PathBuf::from("/r"), PathBuf::from("/r/a")];
        assert!(!within_display_depth(Path::new("/r/a/b"), &roots, Some(1)));
    }

    /// Reverse the operands and ownership moves with them.
    #[test]
    fn naming_the_inner_operand_first_measures_from_it() {
        let roots = vec![PathBuf::from("/r/a"), PathBuf::from("/r")];
        assert!(within_display_depth(Path::new("/r/a/b"), &roots, Some(1)));
    }

    #[test]
    fn deep_paths_obey_component_boundaries_and_large_limits() {
        let mut path = PathBuf::from("/r");
        for _ in 0..256 {
            path.push("child");
        }
        for limit in [0, 1, 255, 256, 257, 1 << 32, u64::MAX] {
            assert_eq!(
                within_display_depth(&path, &roots(), Some(limit)),
                limit >= 256
            );
        }
    }

    #[test]
    fn a_path_outside_every_operand_is_left_alone() {
        assert!(within_display_depth(
            Path::new("/elsewhere/deep/deeper"),
            &roots(),
            Some(1)
        ));
    }
}

#[cfg(test)]
mod max_depth_parsing_tests {
    use super::parse_max_depth;

    /// Every expectation here was read off `du (GNU coreutils) 8.32`, not off
    /// the man page -- the base-0 parse is documented nowhere.
    #[test]
    fn leading_zero_is_octal_like_strtoumax() {
        assert_eq!(parse_max_depth("010"), Some(8));
        assert_eq!(parse_max_depth("0"), Some(0));
        assert_eq!(parse_max_depth("08"), None, "8 is not an octal digit");
    }

    #[test]
    fn hex_is_accepted() {
        assert_eq!(parse_max_depth("0x2"), Some(2));
        assert_eq!(parse_max_depth("0X1f"), Some(31));
        assert_eq!(parse_max_depth("0x"), None);
    }

    #[test]
    fn leading_whitespace_and_plus_are_allowed() {
        assert_eq!(parse_max_depth(" 4"), Some(4));
        assert_eq!(parse_max_depth("+5"), Some(5));
        assert_eq!(parse_max_depth("\t+0x10"), Some(16));
    }

    #[test]
    fn trailing_junk_is_rejected() {
        assert_eq!(parse_max_depth("1 "), None);
        assert_eq!(parse_max_depth("2abc"), None);
        assert_eq!(parse_max_depth("1.5"), None);
        assert_eq!(parse_max_depth("1e3"), None);
        assert_eq!(parse_max_depth("1K"), None);
        assert_eq!(parse_max_depth(""), None);
    }

    #[test]
    fn negatives_are_rejected() {
        assert_eq!(parse_max_depth("-1"), None);
        assert_eq!(parse_max_depth(" -0"), None);
    }

    /// 8.32 accepts UINTMAX_MAX itself and only errors past it.
    #[test]
    fn the_ceiling_is_u64_max() {
        assert_eq!(parse_max_depth("18446744073709551615"), Some(u64::MAX));
        assert_eq!(parse_max_depth("18446744073709551616"), None);
        assert_eq!(
            parse_max_depth("4294967296"),
            Some(4_294_967_296),
            "a value du accepts must not be capped at u32"
        );
    }
}

#[cfg(test)]
mod json_report_tests {
    use std::io;

    use super::*;

    #[derive(Default)]
    struct Sink {
        bytes: Vec<u8>,
        writes: usize,
        fail_flush: bool,
    }

    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                return Err(io::Error::other("flush failed"));
            }
            Ok(())
        }
    }

    #[test]
    fn small_reports_propagate_final_write_and_flush_errors() {
        // Even "[]" cannot fit in this destination. Serialization into the
        // buffer succeeds, so the only chance to see the error is at flush.
        let mut tiny = [0u8; 1];
        let error = write_json_report(tiny.as_mut_slice(), &[]).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::WriteZero
        );

        let mut sink = Sink {
            fail_flush: true,
            ..Sink::default()
        };
        let error = write_json_report(&mut sink, &[]).unwrap_err();
        assert_eq!(sink.bytes, b"[]");
        assert_eq!(error.to_string(), "flush failed");
    }

    #[test]
    fn large_reports_batch_writes_without_changing_json_bytes() {
        let rows: Vec<_> = (0..2048)
            .map(|n| {
                (
                    PathBuf::from(format!("日本語/\"folder\"\\{n}")),
                    hyperdu_core::Stat {
                        logical: n,
                        physical: n * 2,
                        files: n + 1,
                    },
                )
            })
            .collect();
        let mut expected = Vec::new();
        hyperdu_core::report::write_json(&mut expected, &rows).unwrap();
        assert!(expected.len() > 64 * 1024);
        let mut sink = Sink::default();
        write_json_report(&mut sink, &rows).unwrap();
        assert_eq!(sink.bytes, expected);
        assert!(sink.writes > 1 && sink.writes < rows.len());
    }
}
