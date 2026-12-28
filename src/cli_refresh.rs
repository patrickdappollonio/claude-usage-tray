//! Scheduled `/usage` refresh through the user's Claude Code CLI.

use jiff::Timestamp;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, ErrorKind};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::appcache::AppUsage;

const REFRESH_INTERVAL: Duration = Duration::from_secs(600);
const PROCESS_TIMEOUT: Duration = Duration::from_secs(120);
const PROCESS_POLL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub config_dir: PathBuf,
    pub usage: AppUsage,
}

#[derive(Default)]
pub struct Schedule {
    last_attempt: Option<Instant>,
    running: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Start,
    InProgress,
    Skip,
}

impl Schedule {
    pub fn request(&mut self, enabled: bool, manual: bool, now: Instant) -> Request {
        if !enabled {
            return Request::Skip;
        }
        if self.running {
            return Request::InProgress;
        }
        if manual || self.until_due(now) == Some(Duration::ZERO) {
            self.last_attempt = Some(now);
            self.running = true;
            return Request::Start;
        }
        Request::Skip
    }

    pub fn until_due(&self, now: Instant) -> Option<Duration> {
        (!self.running).then(|| {
            self.last_attempt.map_or(Duration::ZERO, |last| {
                REFRESH_INTERVAL.saturating_sub(now.saturating_duration_since(last))
            })
        })
    }

    pub fn complete(&mut self) {
        self.running = false;
    }
}

/// Directories where a `claude` binary commonly lives, relative to the home
/// directory. A tray started by `launchd` or a desktop autostart entry gets
/// the system's bare `PATH`, not the one the user's shell profile builds, so
/// none of these would otherwise be searched.
const HOME_BIN_DIRS: &[&str] = &[
    ".local/bin",    // the native installer
    ".claude/local", // the older self-managed install
    ".npm-global/bin",
    ".bun/bin",
    ".volta/bin",
];

/// The same, for system-wide installs: Homebrew on Apple silicon, on Intel,
/// and on Linux.
const SYSTEM_BIN_DIRS: &[&str] = &[
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/home/linuxbrew/.linuxbrew/bin",
];

/// The directories to search for `claude`, and to hand the child as its
/// `PATH`: everything already on `path_env`, in order, followed by the
/// well-known install directories that are not on it yet.
///
/// The inherited entries stay first so a user who arranged their `PATH` on
/// purpose keeps the `claude` they chose. The child gets the whole list, not
/// just the resolved binary, because an npm-installed `claude` is a script
/// that needs to find `node` next to it.
pub fn search_dirs(path_env: Option<&OsStr>, home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = path_env
        .map(|path| std::env::split_paths(path).collect())
        .unwrap_or_default();
    let home_dirs = home
        .into_iter()
        .flat_map(|home| HOME_BIN_DIRS.iter().map(move |dir| home.join(dir)));
    let system_dirs = SYSTEM_BIN_DIRS.iter().map(PathBuf::from);
    for dir in home_dirs.chain(system_dirs) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Whether `path` is a file this process could run. `metadata` follows
/// symlinks: the native installer's `~/.local/bin/claude` is a link to a
/// versioned binary.
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// The first executable `claude` in `dirs`, if any.
pub fn find_claude(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join("claude"))
        .find(|candidate| is_executable(candidate))
}

/// The binary to run and the `PATH` to run it with.
///
/// `recorded` is where the statusline hook last saw `claude` (see
/// `source::with_claude_path`). It comes first when it still exists, because
/// the hook ran inside Claude Code and saw the user's real `PATH`; the search
/// through `dirs` is the fallback for a hook that has not recorded one yet.
/// The binary's own directory leads the child's `PATH`, since that is where
/// an npm install keeps the `node` its script needs.
pub fn resolve(
    recorded: Option<PathBuf>,
    mut dirs: Vec<PathBuf>,
) -> Option<(PathBuf, Vec<PathBuf>)> {
    let claude = recorded
        .filter(|path| is_executable(path))
        .or_else(|| find_claude(&dirs))?;
    if let Some(parent) = claude.parent() {
        dirs.retain(|dir| dir != parent);
        dirs.insert(0, parent.to_path_buf());
    }
    Some((claude, dirs))
}

pub fn spawn_refresh(enabled: Arc<AtomicBool>, done: impl FnOnce(Option<Report>) + Send + 'static) {
    std::thread::spawn(move || {
        done(refresh(&enabled));
    });
}

fn refresh(enabled: &AtomicBool) -> Option<Report> {
    let discovery = crate::profiles::discover();
    let primary = discovery.profiles.first()?;
    let home = dirs::home_dir();
    let dirs = search_dirs(std::env::var_os("PATH").as_deref(), home.as_deref());
    let recorded = crate::source::recorded_claude_path(&discovery.profiles);
    let (claude, dirs) = resolve(recorded, dirs)?;
    let path = std::env::join_paths(dirs).ok();
    let usage = run_refresh(
        &claude,
        path.as_deref(),
        home.as_deref().unwrap_or(Path::new("/")),
        || enabled.load(Ordering::Relaxed),
    )?;
    Some(Report {
        config_dir: primary.config_dir.clone(),
        usage,
    })
}

fn run_refresh(
    claude: &Path,
    path: Option<&OsStr>,
    home: &Path,
    enabled: impl Fn() -> bool,
) -> Option<AppUsage> {
    // A relative profile is resolved before the child changes to the home directory.
    let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .and_then(|dir| std::path::absolute(dir).ok());
    let command = || {
        if !enabled() {
            return None;
        }
        let mut command = Command::new(claude);
        if let Some(path) = path {
            command.env("PATH", path);
        }
        if let Some(config_dir) = &config_dir {
            command.env("CLAUDE_CONFIG_DIR", config_dir);
        }
        command
            .current_dir(home)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        Some(command)
    };

    let deadline = Instant::now() + PROCESS_TIMEOUT;
    let report = run_structured(command()?, deadline);
    if report.is_none()
        && Instant::now() < deadline
        && let Ok(mut child) = command()?
            .args(["-p", "/usage"])
            .stdout(Stdio::null())
            .spawn()
    {
        wait_for_exit(&mut child, deadline);
    }
    report
}

fn run_structured(mut command: Command, deadline: Instant) -> Option<AppUsage> {
    let (reader, writer) = UnixStream::pair().ok()?;
    reader.set_nonblocking(true).ok()?;
    let mut child = command
        .args([
            "--safe-mode",
            "--strict-mcp-config",
            "--setting-sources",
            "",
            "-p",
            "/usage",
            "--output-format",
            "stream-json",
            "--verbose",
        ])
        .stdout(OwnedFd::from(writer))
        .spawn()
        .ok()?;
    drop(command);

    let report = read_report(BufReader::new(reader), deadline);
    if wait_for_exit(&mut child, deadline) {
        report
    } else {
        None
    }
}

fn wait_for_exit(child: &mut Child, deadline: Instant) -> bool {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(
                    PROCESS_POLL.min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            _ => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

fn read_report(mut stream: impl BufRead, deadline: Instant) -> Option<AppUsage> {
    let mut report = None;
    let mut line = Vec::new();
    while Instant::now() < deadline {
        let bytes = match stream.fill_buf() {
            Ok([]) => break,
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(
                    PROCESS_POLL.min(deadline.saturating_duration_since(Instant::now())),
                );
                continue;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let count = bytes.len();
        for next in bytes.split_inclusive(|&byte| byte == b'\n') {
            line.extend_from_slice(next);
            if next.ends_with(b"\n") {
                report = parse_assistant_report(&line).or(report);
                line.clear();
            }
        }
        stream.consume(count);
    }
    parse_assistant_report(&line).or(report)
}

fn parse_assistant_report(line: &[u8]) -> Option<AppUsage> {
    let event: serde_json::Value = serde_json::from_slice(line).ok()?;
    if event.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let limits = event
        .get("usage_report")?
        .get("rate_limits")?
        .get("limits")?
        .as_array()?;
    crate::appcache::usage_from_limits(limits, Timestamp::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manual_refresh_starts_immediately_and_joins_work_in_progress() {
        let mut schedule = Schedule::default();
        let start = std::time::Instant::now();
        let soon = start + std::time::Duration::from_secs(1);
        assert_eq!(schedule.request(false, true, start), Request::Skip);
        assert_eq!(schedule.request(true, false, start), Request::Start);
        assert_eq!(schedule.request(true, true, soon), Request::InProgress);
        schedule.complete();
        assert_eq!(schedule.request(true, false, soon), Request::Skip);
        assert_eq!(schedule.request(true, true, soon), Request::Start);
    }

    #[test]
    fn reads_weekly_only_quota_from_the_top_level_assistant_report() {
        let stream = br#"noise
{"type":"system","usage_report":{"rate_limits":{"limits":[{"kind":"session","percent":9}]}}}
{"type":"assistant","message":{"usage_report":{"rate_limits":{"limits":[{"kind":"session","percent":8}]}}}}
{"type":"assistant","usage_report":{"rate_limits":{"limits":[]}}}
{"type":"assistant","usage_report":{"rate_limits":{"limits":[{"kind":"weekly_all","percent":93,"resets_at":"2026-12-29T13:00:00+00:00"},{"kind":"weekly_scoped","percent":99,"resets_at":"2026-12-29T13:00:00+00:00","scope":{"model":{"display_name":"Fable"}}}]}}}
{"type":"result","num_turns":0,"usage":{"input_tokens":0}}
"#;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let report = read_report(&stream[..], deadline).expect("usable assistant report");
        assert_eq!(report.session, None);
        assert_eq!(
            report.weekly.as_ref().and_then(|metric| metric.percent),
            Some(93.0)
        );
        assert_eq!(
            report.weekly.and_then(|metric| metric.resets_at),
            "2026-12-29T13:00:00Z".parse().ok()
        );
        assert_eq!(report.scoped.len(), 1);
        assert_eq!(report.scoped[0].name, "Fable");
        assert_eq!(report.scoped[0].metric.percent, Some(99.0));
        assert!(report.fetched_at.is_some());

        let session_stream = br#"{"type":"assistant","usage_report":{"rate_limits":{"limits":[{"kind":"session","percent":11}]}}}"#;
        let report = read_report(&session_stream[..], deadline).expect("session report");
        assert_eq!(report.session.and_then(|metric| metric.percent), Some(11.0));
    }

    #[test]
    fn uses_the_structured_report_or_falls_back_to_plain_usage() {
        let temp = crate::testutil::TempDir::new("cli-refresh-fallback");
        let claude = temp.path().join("claude");
        std::fs::write(
            &claude,
            r#"#!/bin/sh
case "$#" in
    9)
        [ "$1" = --safe-mode ] && [ "$2" = --strict-mcp-config ] &&
        [ "$3" = --setting-sources ] && [ -z "$4" ] &&
        [ "$5" = -p ] && [ "$6" = /usage ] &&
        [ "$7" = --output-format ] && [ "$8" = stream-json ] &&
        [ "$9" = --verbose ] || exit 2
        echo structured >> attempts
        [ ! -e unsupported ] || exit 2
        if [ -e report ]; then
            cat report
        fi
        echo '{"type":"result","num_turns":0}'
        ;;
    2)
        [ "$1" = -p ] && [ "$2" = /usage ] || exit 2
        echo plain >> attempts
        ;;
esac
"#,
        )
        .expect("write fake Claude CLI");
        crate::testutil::set_mode(&claude, 0o755);

        let attempts = temp.path().join("attempts");
        let enabled = || !attempts.exists();
        assert!(run_refresh(&claude, None, temp.path(), enabled).is_none());
        assert!(run_refresh(&claude, None, temp.path(), enabled).is_none());
        assert_eq!(
            std::fs::read_to_string(&attempts).expect("read attempts"),
            "structured\n"
        );
        std::fs::write(&attempts, "").expect("clear attempts");

        assert!(run_refresh(&claude, None, temp.path(), || true).is_none());
        std::fs::write(temp.path().join("unsupported"), "").expect("disable stream support");
        assert!(run_refresh(&claude, None, temp.path(), || true).is_none());
        assert_eq!(
            std::fs::read_to_string(&attempts).expect("read attempts"),
            "structured\nplain\nstructured\nplain\n"
        );

        std::fs::remove_file(temp.path().join("unsupported")).expect("enable stream support");
        std::fs::write(
            temp.path().join("report"),
            r#"{"type":"assistant","usage_report":{"rate_limits":{"limits":[{"kind":"weekly_all","percent":93}]}}}
"#,
        )
        .expect("write usage report");
        let report = run_refresh(&claude, None, temp.path(), || true).expect("structured report");
        assert_eq!(report.weekly.and_then(|metric| metric.percent), Some(93.0));
        assert_eq!(
            std::fs::read_to_string(&attempts).expect("read attempts"),
            "structured\nplain\nstructured\nplain\nstructured\n"
        );
    }

    #[test]
    fn disabled_never_refreshes() {
        let mut schedule = Schedule::default();
        assert_eq!(
            schedule.request(false, false, Instant::now()),
            Request::Skip
        );
    }

    #[test]
    fn an_idle_attempt_is_due_again_after_ten_minutes() {
        let mut schedule = Schedule::default();
        let start = Instant::now();
        assert_eq!(schedule.request(true, false, start), Request::Start);
        schedule.complete();
        assert_eq!(
            schedule.request(true, false, start + Duration::from_secs(599)),
            Request::Skip
        );
        assert_eq!(
            schedule.request(true, false, start + Duration::from_secs(600)),
            Request::Start
        );
    }

    fn fake_claude(dir: &Path, mode: u32) {
        std::fs::create_dir_all(dir).expect("create bin dir");
        let path = dir.join("claude");
        std::fs::write(&path, "#!/bin/sh\n").expect("write claude");
        crate::testutil::set_mode(&path, mode);
    }

    #[test]
    fn search_dirs_adds_the_install_dirs_a_launchd_path_lacks() {
        // The `PATH` a LaunchAgent really gets on macOS.
        let dirs = search_dirs(
            Some(OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin")),
            Some(Path::new("/Users/someone")),
        );
        assert_eq!(dirs[0], Path::new("/usr/bin"), "inherited entries first");
        assert!(dirs.contains(&PathBuf::from("/Users/someone/.local/bin")));
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert_eq!(
            dirs.iter()
                .filter(|dir| *dir == Path::new("/usr/local/bin"))
                .count(),
            1,
            "a directory already on PATH is not repeated"
        );
    }

    #[test]
    fn search_dirs_without_a_path_or_home_still_has_the_system_dirs() {
        let dirs = search_dirs(None, None);
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
    }

    #[test]
    fn find_claude_sees_a_binary_outside_the_inherited_path() {
        let temp = crate::testutil::TempDir::new("cli-refresh-find");
        let home = temp.path().join("home");
        fake_claude(&home.join(".local/bin"), 0o755);

        let dirs = search_dirs(Some(OsStr::new("/usr/bin:/bin")), Some(&home));
        // Skip on a host that has a real `claude` in /usr/bin or /bin.
        if dirs[..2].iter().any(|dir| dir.join("claude").exists()) {
            return;
        }
        assert_eq!(find_claude(&dirs), Some(home.join(".local/bin/claude")));
    }

    #[test]
    fn find_claude_prefers_the_inherited_path() {
        let temp = crate::testutil::TempDir::new("cli-refresh-prefer");
        let chosen = temp.path().join("chosen");
        let home = temp.path().join("home");
        fake_claude(&chosen, 0o755);
        fake_claude(&home.join(".local/bin"), 0o755);

        let dirs = search_dirs(Some(chosen.as_os_str()), Some(&home));
        assert_eq!(find_claude(&dirs), Some(chosen.join("claude")));
    }

    #[test]
    fn find_claude_skips_a_file_that_is_not_executable() {
        let temp = crate::testutil::TempDir::new("cli-refresh-noexec");
        fake_claude(temp.path(), 0o644);
        assert_eq!(find_claude(&[temp.path().to_path_buf()]), None);
    }

    #[test]
    fn find_claude_with_nothing_installed_is_none() {
        let temp = crate::testutil::TempDir::new("cli-refresh-none");
        assert_eq!(find_claude(&[temp.path().to_path_buf()]), None);
    }

    #[test]
    fn resolve_prefers_the_path_the_hook_recorded() {
        let temp = crate::testutil::TempDir::new("cli-refresh-recorded");
        let odd = temp.path().join("nvm/versions/node/bin");
        let usual = temp.path().join("usual");
        fake_claude(&odd, 0o755);
        fake_claude(&usual, 0o755);

        let (claude, dirs) =
            resolve(Some(odd.join("claude")), vec![usual.clone()]).expect("resolves");
        assert_eq!(claude, odd.join("claude"));
        assert_eq!(dirs, vec![odd, usual], "the binary's directory leads PATH");
    }

    #[test]
    fn resolve_falls_back_to_the_search_when_the_recorded_path_is_gone() {
        let temp = crate::testutil::TempDir::new("cli-refresh-gone");
        let usual = temp.path().join("usual");
        fake_claude(&usual, 0o755);

        let (claude, dirs) = resolve(
            Some(temp.path().join("uninstalled/claude")),
            vec![PathBuf::from("/usr/bin"), usual.clone()],
        )
        .expect("resolves");
        assert_eq!(claude, usual.join("claude"));
        assert_eq!(dirs, vec![usual, PathBuf::from("/usr/bin")]);
    }

    #[test]
    fn resolve_with_nothing_recorded_and_nothing_installed_is_none() {
        let temp = crate::testutil::TempDir::new("cli-refresh-nothing");
        assert_eq!(resolve(None, vec![temp.path().to_path_buf()]), None);
    }
}
