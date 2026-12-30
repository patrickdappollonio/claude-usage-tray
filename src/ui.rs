//! The portable half of the tray: every decision, every piece of user-visible
//! text, and the menu model — with nothing platform-specific in it.
//!
//! Everything that produces user-visible text lives here as a free function
//! taking `now` explicitly, so it can be unit-tested without a desktop, a
//! D-Bus session, or a dependency on the machine's clock and locale.
//! [`TrayCore`] is a thin shell that calls those helpers with the real clock,
//! and the platform backend in [`crate::platform`] is a thin shell around
//! *that*: it renders [`TrayCore::menu`] with its native menu API and hands
//! clicks back through [`TrayCore::activate`].
//!
//! The notification logic is likewise a pure state machine ([`Notifier`]): it
//! decides *whether* an alert should fire and returns a description of it. The
//! actual toast emission happens in `main.rs` via
//! [`crate::platform::notify`], which keeps this module free of side effects.
//!
//! See `docs/superpowers/specs/2026-08-13-claude-usage-tray-design.md`.

use crate::config::{self, Config, IconFollows, IconStyle, NOTIFY_THRESHOLDS, REFRESH_CHOICES};
use crate::icon::IconAppearance;
use crate::menu::{MenuAction, MenuRow, RadioGroup, RadioOption};
use crate::source::{Metric, ProfileUsage, SnapshotState, UsageSnapshot};
use crate::update::Update;
use jiff::Timestamp;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Messages the tray sends to the poll loop in `main.rs`.
#[derive(Clone, Debug, PartialEq)]
pub enum Wake {
    /// The user selected "Check for new data".
    Refresh,
    CliRefreshed(Option<crate::cli_refresh::Report>),
    CliRefreshChanged,
    /// Re-read the cache without requesting a CLI refresh.
    ShowStatus,
    /// The refresh interval changed: re-arm the timer with the new value
    /// instead of finishing the current (possibly 60 s) wait. Not a refresh —
    /// it neither re-reads the cache nor notifies.
    IntervalChanged,
    /// A notification setting changed: cut the current wait short so the poll
    /// loop picks the new preferences up from the shared state immediately
    /// rather than up to a minute later. Like `IntervalChanged`, it neither
    /// re-reads the cache nor notifies.
    NotifyChanged,
    /// Install the statusline hook (menu "Install hook", offered only while
    /// there is no data). The install itself runs in the poll loop rather than
    /// in the D-Bus callback, so the menu never blocks on filesystem work.
    InstallHook,
    /// The resolved icon appearance changed — either the user picked a
    /// different `Icon style`, or (under `mono-auto`) the desktop switched
    /// between its light and dark themes. The poll loop pushes a property
    /// update so the new icon reaches the tray host immediately; like the
    /// other settings wakes it neither re-reads the cache nor notifies.
    AppearanceChanged,
    /// A newer release was found by the update checker thread. The release
    /// itself lives in shared state ([`UpdateHandle`]); this only asks the
    /// poll loop to push a property update so the extra menu row appears
    /// without waiting for the next tick. Like the other settings wakes it
    /// neither re-reads the cache nor notifies — an update is worth a menu
    /// row, not a toast.
    UpdateAvailable,
    /// The user picked which profile the icon follows. The poll loop re-reads
    /// right away, without a toast, so the icon switches immediately.
    IconFollowsChanged,
    /// Shut the tray down and exit the process (menu "Quit").
    Quit,
}

/// Label of the menu row offered once the binary on disk has been replaced.
pub const RESTART_TO_UPDATE_LABEL: &str = "⟳ Restart to update";

/// Body of the toast shown the moment that replacement is noticed. Said once,
/// because the menu row keeps the offer standing afterwards.
pub const RESTART_TO_UPDATE_TOAST: &str = "Update installed — restart to apply";

/// The countdown suffix for a reset timestamp: `resets in 45 min`,
/// `resets in 17 h`, `resets in 3 d` — relative rather than a wall-clock
/// time, so the reader never has to do the subtraction themselves. Computed
/// from `now` on every render; the poll loop re-renders when the text would
/// change, so it stays true without any new data arriving.
///
/// `None` once the moment has passed: the readers have already zeroed the
/// percentage for a rolled-over window, and counting *up* from a reset would
/// only describe how stale the cache is — the freshness line already does
/// that job.
pub fn reset_suffix(at: Timestamp, now: Timestamp) -> Option<String> {
    reset_countdown(at, now).map(|countdown| format!("resets in {countdown}"))
}

/// The time left until `at`, as `<1 min`, `45 min`, `17 h` or `3 d`; `None`
/// once it has passed. See [`reset_suffix`].
fn reset_countdown(at: Timestamp, now: Timestamp) -> Option<String> {
    countdown(at, now, false)
}

fn countdown(at: Timestamp, now: Timestamp, concise: bool) -> Option<String> {
    let secs = at.as_second() - now.as_second();
    if secs <= 0 {
        None
    } else if secs < 60 {
        Some(if concise { "<1m" } else { "<1 min" }.to_string())
    } else {
        Some(duration_text(secs, concise))
    }
}

/// `Session: 42% · resets in 3 h`
pub fn session_line(metric: Option<&Metric>, now: Timestamp, concise: bool) -> String {
    metric_line("Session", metric, now, concise)
}

/// `Weekly: 61% · resets in 3 d`
pub fn weekly_line(metric: Option<&Metric>, now: Timestamp, concise: bool) -> String {
    metric_line("Weekly", metric, now, concise)
}

/// `Fable weekly: 71% · resets in 12 h` — one per-model bucket from the
/// app cache, plus ` · as of 2 h ago` once the blob it came from is more than
/// an hour old. The suffix threshold is deliberately looser than the hook's
/// 600 s staleness rule: Claude Code only refreshes the blob now and then,
/// weekly percentages move slowly, and flagging the age on nearly every
/// render would be noise rather than information.
pub fn scoped_line(
    scoped: &crate::appcache::ScopedMetric,
    fetched_at: Option<Timestamp>,
    now: Timestamp,
    concise: bool,
) -> String {
    let line = metric_line(
        &format!("{} weekly", scoped.name),
        Some(&scoped.metric),
        now,
        concise,
    );
    match fetched_at {
        Some(at) if age_secs(at, now) > SCOPED_AGE_SUFFIX_SECS => {
            let age = duration_text(age_secs(at, now), concise);
            let separator = if concise { ", " } else { " · " };
            format!("{line}{separator}as of {age} ago")
        }
        _ => line,
    }
}

/// Age beyond which a scoped row admits how old its data is.
const SCOPED_AGE_SUFFIX_SECS: i64 = 3600;

fn metric_line(label: &str, metric: Option<&Metric>, now: Timestamp, concise: bool) -> String {
    let Some(metric) = metric else {
        return format!("{label}: no data");
    };
    let percent = match metric.percent {
        Some(p) => format!("{}%", p.round()),
        // Em dash: the window exists in the cache but carries no percentage.
        None => "—".to_string(),
    };
    match metric.resets_at.and_then(|at| countdown(at, now, concise)) {
        Some(time) if concise => format!("{label}: {percent}, resets in {time}"),
        Some(time) => format!("{label}: {percent} · resets in {time}"),
        None => format!("{label}: {percent}"),
    }
}

/// Age of a cache written at `at`, in seconds, as seen from `now`.
///
/// Clamped at zero: a cache written "in the future" only means the writer's
/// clock ran slightly ahead, not that time moved back.
fn age_secs(at: Timestamp, now: Timestamp) -> i64 {
    (now.as_second() - at.as_second()).max(0)
}

/// Turns an age in seconds into a short elapsed-time phrase: `45 min`, `12 h`,
/// `3 d`.
///
/// A wall-clock time is a poor way to describe a long gap — `Stale since
/// 21:13` reads as "an hour ago" whether the cache is one hour or three days
/// old, and the reader has to do the subtraction. The unit widens as the gap
/// grows so the number stays small and immediately meaningful: minutes below
/// an hour, whole hours (rounded to the nearest) up to two days, whole days
/// beyond that.
fn humanize_age(secs: i64) -> String {
    duration_text(secs, false)
}

fn duration_text(secs: i64, concise: bool) -> String {
    const HOUR: i64 = 3600;
    const DAY: i64 = 86_400;
    if secs < HOUR {
        let unit = if concise { "m" } else { " min" };
        return format!("{}{unit}", secs / 60);
    }
    // Rounded, not truncated: 119 minutes is much better described as "2 h"
    // than as "1 h".
    let hours = (secs + HOUR / 2) / HOUR;
    let space = if concise { "" } else { " " };
    if hours < 48 {
        format!("{hours}{space}h")
    } else {
        format!("{}{space}d", (secs + DAY / 2) / DAY)
    }
}

/// The third menu row: freshness of the cache, or an explanation of why there
/// is nothing to show.
pub fn status_line(snapshot: &UsageSnapshot, now: Timestamp) -> String {
    match snapshot.state {
        // First-run wording: the actionable `Install hook` item sits directly
        // under this row, so the row states the diagnosis and the item is the
        // instruction.
        SnapshotState::Missing => "⚠ Hook not installed — no data".to_string(),
        SnapshotState::Stale => match snapshot.written_at {
            Some(at) => format!(
                "⚠ Claude Code CLI last reported {} ago",
                humanize_age(age_secs(at, now))
            ),
            None => "⚠ Stale".to_string(),
        },
        SnapshotState::Fresh => match snapshot.written_at {
            Some(at) => match age_secs(at, now) / 60 {
                0 => "Updated by Claude Code CLI just now".to_string(),
                1 => "Updated by Claude Code CLI 1 min ago".to_string(),
                mins if mins < 60 => format!("Updated by Claude Code CLI {mins} min ago"),
                mins => format!("Updated by Claude Code CLI {} hr ago", mins / 60),
            },
            None => "Updated by Claude Code CLI recently".to_string(),
        },
    }
}

fn usage_lines(snapshot: &UsageSnapshot, now: Timestamp, concise: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let scoped_only = concise
        && [&snapshot.session, &snapshot.weekly]
            .into_iter()
            .all(|metric| metric.as_ref().is_none_or(|m| m.percent.is_none()));
    if !scoped_only {
        if !snapshot.has_no_session_limit() {
            lines.push(session_line(snapshot.session.as_ref(), now, concise));
        }
        lines.push(weekly_line(snapshot.weekly.as_ref(), now, concise));
    }
    for scoped in &snapshot.scoped {
        if scoped_only && scoped.metric.percent.is_none() {
            continue;
        }
        lines.push(scoped_line(
            scoped,
            snapshot.scoped_fetched_at,
            now,
            concise,
        ));
    }
    lines
}

fn info_lines(snapshot: &UsageSnapshot, now: Timestamp, show_forecast: bool) -> Vec<String> {
    let mut lines = usage_lines(snapshot, now, false);
    if show_forecast {
        lines.extend(forecast_lines(snapshot, now, false));
    }
    lines.push(status_line(snapshot, now));
    lines
}

/// The heading above one profile's rows when there is more than one: a
/// filled dot for the profile the icon shows, a hollow one for the rest.
pub fn profile_heading(profile: &ProfileUsage) -> String {
    let dot = if profile.on_icon { '●' } else { '○' };
    format!("{dot} Profile: {}", profile.name)
}

/// All the info rows joined with newlines, for the tooltip body. With more
/// than one profile, each gets its heading and its own rows.
pub fn tooltip_text(snapshot: &UsageSnapshot, now: Timestamp, show_forecast: bool) -> String {
    if snapshot.profiles.is_empty() {
        return info_lines(snapshot, now, show_forecast).join("\n");
    }
    snapshot
        .profiles
        .iter()
        .map(|profile| {
            let mut lines = vec![profile_heading(profile)];
            lines.extend(info_lines(&profile.snapshot, now, show_forecast));
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `Session 7%` / `Session —` — the compact form used in the refresh toast.
fn short_metric(label: &str, metric: Option<&Metric>) -> String {
    match metric.and_then(|metric| metric.percent) {
        Some(percent) => format!("{label} {}%", percent.round()),
        None => format!("{label} —"),
    }
}

/// `Session 7%, Weekly 40%`, or just `Weekly 40%` for an account without a
/// 5-hour limit.
fn short_metrics(snapshot: &UsageSnapshot) -> String {
    let weekly = short_metric("Weekly", snapshot.weekly.as_ref());
    if snapshot.has_no_session_limit() {
        weekly
    } else {
        format!(
            "{}, {weekly}",
            short_metric("Session", snapshot.session.as_ref())
        )
    }
}

/// Body of the notification shown after a manual refresh.
pub fn refresh_message(
    previous: &UsageSnapshot,
    current: &UsageSnapshot,
    now: Timestamp,
) -> String {
    if !current.profiles.is_empty() {
        return profiles_refresh_message(previous, current, now);
    }
    if current.state == SnapshotState::Missing {
        return "No data — install the statusline hook".to_string();
    }
    if has_new_usage(Some(previous), current) {
        return format!("Updated — {}", short_metrics(current));
    }
    match current.written_at {
        Some(at) => format!(
            "No new data — Claude Code last reported {} ago",
            humanize_age(age_secs(at, now))
        ),
        None => {
            "Claude hasn't reported any usage yet — open Claude Code and send a prompt to update"
                .to_string()
        }
    }
}

fn has_new_usage(previous: Option<&UsageSnapshot>, current: &UsageSnapshot) -> bool {
    (current.written_at.is_some() && current.written_at != previous.and_then(|s| s.written_at))
        || (current.weekly_fetched_at.is_some()
            && current.weekly_fetched_at != previous.and_then(|s| s.weekly_fetched_at))
        || (!current.scoped.is_empty()
            && current.scoped_fetched_at.is_some()
            && current.scoped_fetched_at != previous.and_then(|s| s.scoped_fetched_at))
}

/// [`refresh_message`] with more than one profile: names every profile that
/// reported something new, or else says when the latest report was.
fn profiles_refresh_message(
    previous: &UsageSnapshot,
    current: &UsageSnapshot,
    now: Timestamp,
) -> String {
    let readings = || current.profiles.iter().map(|profile| &profile.snapshot);
    if readings().all(|snapshot| snapshot.state == SnapshotState::Missing) {
        return "No data — install the statusline hook".to_string();
    }
    let before = |name: &str| {
        previous
            .profiles
            .iter()
            .find(|profile| profile.name == name)
            .map(|profile| &profile.snapshot)
    };
    let updated: Vec<String> = current
        .profiles
        .iter()
        .filter(|profile| has_new_usage(before(&profile.name), &profile.snapshot))
        .map(|profile| format!("{}: {}", profile.name, short_metrics(&profile.snapshot)))
        .collect();
    if !updated.is_empty() {
        return format!("Updated — {}", updated.join("; "));
    }
    match readings().filter_map(|snapshot| snapshot.written_at).max() {
        Some(at) => format!(
            "No new data — Claude Code last reported {} ago",
            humanize_age(age_secs(at, now))
        ),
        None => {
            "Claude hasn't reported any usage yet — open Claude Code and send a prompt to update"
                .to_string()
        }
    }
}

/// One metric's contribution to [`status_message`]: `32% of your 5-hour
/// session (resets in 3 h)`. `None` when the percentage itself is unknown —
/// a window that exists in the cache but carries no percentage is treated the
/// same as no window at all, matching [`short_metric`]. The parenthetical
/// follows [`reset_suffix`]'s rules, so an already-passed reset gets none.
fn status_clause(noun: &str, metric: Option<&Metric>, now: Timestamp) -> Option<String> {
    let percent = metric?.percent?;
    let base = format!("{}% of your {noun}", percent.round());
    match metric?.resets_at.and_then(|at| reset_suffix(at, now)) {
        Some(suffix) => Some(format!("{base} ({suffix})")),
        None => Some(base),
    }
}

enum TimeStyle {
    Sentence,
    Menu,
    Concise,
}

fn forecast_time(secs: i64, style: TimeStyle) -> String {
    let (prefix, separator, minute, hour, day) = match style {
        TimeStyle::Sentence => ("about ", " and ", " minute", " hour", " day"),
        TimeStyle::Menu => ("~", " ", " min", " h", " d"),
        TimeStyle::Concise => ("~", "", "m", "h", "d"),
    };
    let minutes = secs / 60;
    if minutes == 0 {
        return match style {
            TimeStyle::Sentence => "under a minute".into(),
            _ => format!("under 1{minute}"),
        };
    }
    let hours = minutes / 60;
    let (major, minor, units) = match hours {
        0 => (minutes, 0, (minute, "")),
        1..24 => (hours, minutes % 60, (hour, minute)),
        _ => (hours / 24, hours % 24, (day, hour)),
    };
    let part = |amount, unit| {
        let suffix = if matches!(style, TimeStyle::Sentence) && amount != 1 {
            "s"
        } else {
            ""
        };
        format!("{amount}{unit}{suffix}")
    };
    let mut time = format!("{prefix}{}", part(major, units.0));
    if minor > 0 {
        time.push_str(separator);
        time.push_str(&part(minor, units.1));
    }
    time
}

enum Forecast {
    Lasts,
    RunsOutIn(i64),
}

fn forecast(
    metric: Option<&Metric>,
    fetched_at: Option<Timestamp>,
    now: Timestamp,
    window_secs: i64,
) -> Option<Forecast> {
    let metric = metric?;
    let percent = metric.percent?;
    let remaining = metric.resets_at?.as_second() - now.as_second();
    if !(1..window_secs).contains(&remaining)
        || !(0.0..100.0).contains(&percent)
        || percent.round() == 100.0
        || crate::source::classify(fetched_at, now) != SnapshotState::Fresh
    {
        return None;
    }
    let age = fetched_at.map_or(0, |at| age_secs(at, now));
    let elapsed = (window_secs - remaining - age) as f64;
    if elapsed <= 0.0 {
        return None;
    }
    if percent * window_secs as f64 <= elapsed * 100.0 {
        return Some(Forecast::Lasts);
    }
    let until_limit = elapsed * (100.0 - percent) / percent - age as f64;
    (until_limit > 0.0).then_some(Forecast::RunsOutIn(until_limit as i64))
}

fn forecasts(snapshot: &UsageSnapshot, now: Timestamp) -> [Option<Forecast>; 2] {
    if snapshot.state != SnapshotState::Fresh {
        return [None, None];
    }
    [
        forecast(
            snapshot.session.as_ref(),
            snapshot.session_fetched_at,
            now,
            5 * 3600,
        ),
        forecast(
            snapshot.weekly.as_ref(),
            snapshot.weekly_fetched_at,
            now,
            7 * 24 * 3600,
        ),
    ]
}

fn forecast_lines(snapshot: &UsageSnapshot, now: Timestamp, concise: bool) -> Vec<String> {
    let names = ["Session", if concise { "Weekly" } else { "Weekly quota" }];
    names
        .into_iter()
        .zip(forecasts(snapshot, now))
        .filter_map(|(name, estimate)| {
            Some(match estimate? {
                Forecast::Lasts if concise => format!("{name}: on pace"),
                Forecast::Lasts => format!("{name} should last until reset"),
                Forecast::RunsOutIn(secs) if concise => {
                    format!("{name} left: {}", forecast_time(secs, TimeStyle::Concise))
                }
                Forecast::RunsOutIn(secs) => format!(
                    "{name} may run out in {}",
                    forecast_time(secs, TimeStyle::Menu)
                ),
            })
        })
        .collect()
}

fn forecast_sentence(snapshot: &UsageSnapshot, now: Timestamp) -> Option<String> {
    use Forecast::{Lasts, RunsOutIn};
    let time = |secs| forecast_time(secs, TimeStyle::Sentence);
    let clause = match forecasts(snapshot, now) {
        [None, None] => return None,
        [Some(Lasts), Some(Lasts)] => "both quotas should last until reset".to_string(),
        [Some(Lasts), None] => "your session quota should last until reset".to_string(),
        [None, Some(Lasts)] => "your weekly quota should last until reset".to_string(),
        [Some(RunsOutIn(session)), Some(RunsOutIn(weekly))] => format!(
            "you’ll reach your session limit in {} and your weekly limit in {}",
            time(session),
            time(weekly)
        ),
        [Some(RunsOutIn(secs)), None] => {
            format!("you’ll reach your session limit in {}", time(secs))
        }
        [None, Some(RunsOutIn(secs))] => {
            format!("you’ll reach your weekly limit in {}", time(secs))
        }
        [Some(RunsOutIn(secs)), Some(Lasts)] => format!(
            "you’ll reach your session limit in {}, but your weekly quota should last until reset",
            time(secs)
        ),
        [Some(Lasts), Some(RunsOutIn(secs))] => format!(
            "you’ll reach your weekly limit in {}, but your session quota should last until reset",
            time(secs)
        ),
    };
    Some(format!("At this pace, {clause}."))
}

fn reached_lines(snapshot: &UsageSnapshot, now: Timestamp, concise: bool) -> Vec<&'static str> {
    if snapshot.state != SnapshotState::Fresh {
        return Vec::new();
    }
    let reached = |metric: Option<&Metric>, fetched_at| {
        metric.is_some_and(|m| {
            m.percent.is_some_and(|p| p.is_finite() && p >= 100.0)
                && m.resets_at.is_none_or(|at| at > now)
        }) && crate::source::classify(fetched_at, now) == SnapshotState::Fresh
    };
    let session = reached(snapshot.session.as_ref(), snapshot.session_fetched_at);
    let weekly = reached(snapshot.weekly.as_ref(), snapshot.weekly_fetched_at);
    match (session, weekly, concise) {
        (false, false, _) => vec![],
        (true, true, true) => vec!["Session limit reached.", "Weekly limit reached."],
        (true, false, true) => vec!["Session limit reached."],
        (false, true, true) => vec!["Weekly limit reached."],
        (true, true, false) => vec!["You’ve reached your session and weekly limits."],
        (true, false, false) => vec!["You’ve reached your session limit."],
        (false, true, false) => vec!["You’ve reached your weekly limit."],
    }
}

/// On-demand usage summary. Unlike [`refresh_message`], it doesn't compare snapshots.
pub fn status_message(snapshot: &UsageSnapshot, now: Timestamp, prefs: &NotifyPrefs) -> String {
    let mut usage = Vec::new();
    let mut reached = Vec::new();
    let mut estimates = Vec::new();
    let mut append = |name: Option<&str>, reading: &UsageSnapshot| {
        let label = name.map(|n| format!("{n}: ")).unwrap_or_default();
        let mut lines = if prefs.concise_notifications && reading.state != SnapshotState::Missing {
            usage_lines(reading, now, true)
        } else {
            Vec::new()
        };
        let summary = if lines.is_empty() {
            status_sentence(reading, now)
        } else {
            if reading.state == SnapshotState::Stale {
                lines.push(status_line(reading, now));
            }
            for line in &mut lines {
                line.push('.');
            }
            lines.join("\n")
        };
        usage.push(format!("{label}{summary}"));
        if prefs.show_usage_forecast {
            reached.extend(
                reached_lines(reading, now, prefs.concise_notifications)
                    .into_iter()
                    .map(|line| format!("{label}{line}")),
            );
            if prefs.concise_notifications {
                estimates.extend(
                    forecast_lines(reading, now, true)
                        .into_iter()
                        .map(|line| format!("{label}{line}.")),
                );
            } else if let Some(sentence) = forecast_sentence(reading, now) {
                estimates.push(format!("{label}{sentence}"));
            }
        }
    };
    if snapshot.profiles.is_empty() {
        append(None, snapshot);
    } else {
        for profile in &snapshot.profiles {
            append(Some(&profile.name), &profile.snapshot);
        }
    }
    usage.extend(reached);
    usage.extend(estimates);
    let separator = if prefs.concise_notifications || !snapshot.profiles.is_empty() {
        "\n"
    } else {
        " "
    };
    usage.join(separator)
}

fn status_sentence(snapshot: &UsageSnapshot, now: Timestamp) -> String {
    if snapshot.state == SnapshotState::Missing {
        return "No usage data — install the statusline hook.".to_string();
    }

    let session = status_clause("5-hour session", snapshot.session.as_ref(), now);
    let weekly = status_clause("weekly limit", snapshot.weekly.as_ref(), now);
    let mut sentence = match (session, weekly) {
        (Some(session), Some(weekly)) => format!("You've used {session} and {weekly}."),
        (Some(session), None) => format!("You've used {session}; weekly usage is unknown."),
        (None, Some(weekly)) if snapshot.has_no_session_limit() => {
            format!("You've used {weekly}.")
        }
        (None, Some(weekly)) => format!("You've used {weekly}; session usage is unknown."),
        (None, None) => String::new(),
    };

    for scoped in &snapshot.scoped {
        if let Some(clause) = status_clause(
            &format!("{} weekly limit", scoped.name),
            Some(&scoped.metric),
            now,
        ) {
            if !sentence.is_empty() {
                sentence.push(' ');
            }
            sentence.push_str(&format!("You've used {clause}."));
        }
    }
    if sentence.is_empty() {
        sentence.push_str(
            "Claude hasn't reported any usage yet — open Claude Code and send a prompt to update.",
        );
    }

    if snapshot.state == SnapshotState::Stale
        && let Some(at) = snapshot.written_at
    {
        sentence.push_str(&format!(
            " Claude Code CLI last reported {} ago.",
            humanize_age(age_secs(at, now))
        ));
    }

    sentence
}

/// Whether the menu should offer the `Install hook` item: whenever the
/// statusline hook's own cache is absent — even if app-cache data is filling
/// in, because installing the hook would make the tray fresher. Once the hook
/// cache exists (even a stale one) the hook is demonstrably installed and the
/// item would be noise.
pub fn shows_install_item(snapshot: &UsageSnapshot) -> bool {
    snapshot.hook_missing || snapshot.state == SnapshotState::Missing
}

/// True when two snapshots differ in anything the tray displays. Used to avoid
/// pushing (and re-rendering) an identical icon every poll tick.
pub fn snapshot_changed(a: &UsageSnapshot, b: &UsageSnapshot) -> bool {
    a.state != b.state
        || a.written_at != b.written_at
        || a.session != b.session
        || a.session_fetched_at != b.session_fetched_at
        || a.weekly != b.weekly
        || a.weekly_fetched_at != b.weekly_fetched_at
        || a.scoped != b.scoped
        || a.scoped_fetched_at != b.scoped_fetched_at
        || a.hook_missing != b.hook_missing
        || a.profiles.len() != b.profiles.len()
        || a.profiles.iter().zip(&b.profiles).any(|(a, b)| {
            a.name != b.name || a.on_icon != b.on_icon || snapshot_changed(&a.snapshot, &b.snapshot)
        })
}

/// A threshold crossing the poll loop should turn into a desktop notification.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageAlert {
    /// The window whose usage crossed the threshold.
    pub window: UsageWindow,
    /// The threshold that was crossed — one of [`NOTIFY_THRESHOLDS`].
    pub threshold: u8,
    /// The percentage that triggered it.
    pub percent: f64,
    /// When the window resets, if the reading carried it.
    pub resets_at: Option<Timestamp>,
    /// Whether the notification should use critical urgency.
    pub critical: bool,
    /// The profile it is about, when there is more than one.
    pub profile: Option<String>,
}

impl UsageAlert {
    /// Notification title.
    pub fn summary(&self) -> String {
        let summary = format!(
            "Claude {} usage {}%",
            self.window.name(),
            self.percent.round()
        );
        match &self.profile {
            Some(profile) => format!("{summary} ({profile})"),
            None => summary,
        }
    }

    /// Notification body, with the time left until the reset as seen from
    /// `now` when the reading carried one.
    pub fn body(&self, now: Timestamp) -> String {
        let window = self.window.phrase();
        let countdown = self.resets_at.and_then(|at| reset_countdown(at, now));
        if self.threshold >= 100 {
            match countdown {
                Some(countdown) => format!(
                    "{window} is fully used. Further requests will wait for the reset in {countdown}."
                ),
                None => {
                    format!("{window} is fully used. Further requests will wait for the reset.")
                }
            }
        } else {
            let body = if self.critical {
                format!(
                    "{window} is above {}%. You are close to the limit.",
                    self.threshold
                )
            } else {
                format!("{window} has passed {}% usage.", self.threshold)
            };
            match countdown {
                Some(countdown) => format!("{body} It resets in {countdown}."),
                None => body,
            }
        }
    }

    /// The notification slot this alert replaces: one per window per
    /// profile, so a weekly alert never hides a session one.
    pub fn slot(&self) -> String {
        format!(
            "{}/{}",
            self.profile.as_deref().unwrap_or_default(),
            self.window.slot()
        )
    }
}

/// How far a window's `resets_at` may move between two readings and still
/// count as *the same* window.
///
/// Reported reset times are not perfectly stable — they can shift by a few
/// seconds between reports — and the notifier treats a new window as a reason
/// to re-arm every threshold. Without a tolerance, a source whose `resets_at`
/// creeps forward re-fires the same alert on every poll (which is exactly what
/// a staged `kayfabe.json` used to do, several times a minute). A real
/// rollover moves the reset time by the whole window length — hours — so a
/// minute of slack cannot hide one.
const WINDOW_JITTER_TOLERANCE_SECS: i64 = 60;

/// Whether two `resets_at` readings describe the same window, within
/// [`WINDOW_JITTER_TOLERANCE_SECS`].
fn same_window(a: Timestamp, b: Timestamp) -> bool {
    (a.as_second() - b.as_second()).abs() <= WINDOW_JITTER_TOLERANCE_SECS
}

/// Pure state machine deciding when a threshold notification should fire.
///
/// Each threshold fires once per window. The only thing that re-arms it is
/// `resets_at` moving by more than [`WINDOW_JITTER_TOLERANCE_SECS`] (a new
/// 5-hour window began; smaller movements are jitter, not a rollover). A
/// percentage that *falls* inside the same window does **not** re-arm
/// anything: real usage never goes down within a window, so a lower reading
/// means the merge switched to a source that rounds differently (the hook
/// cache and the app cache routinely disagree by a point), and re-arming on
/// the dip would announce the same crossing on every flip. Readings without
/// a percentage are ignored entirely, and readings without a reset time keep
/// the current window rather than counting as a new one, so a temporarily
/// incomplete cache cannot cause a duplicate alert.
///
/// The **first reading that carries a percentage is a baseline, not a
/// crossing**: every threshold at or below it is recorded as delivered and
/// nothing is emitted. Without that, restarting the tray at 82% would
/// re-announce the 75% crossing that happened before it started, every time.
/// "First" means the first *real* percentage, so a tray started before any
/// usage data exists baselines off the first genuine reading rather than off
/// the emptiness that preceded it. This is also why no notification state has
/// to survive a restart: the first reading reconstructs it.
///
/// Fired state is tracked for *every* threshold in [`NOTIFY_THRESHOLDS`],
/// including the ones currently switched off. That is what makes toggling
/// safe: a threshold the user re-enables while usage is already past it is
/// recorded as delivered, so it stays quiet until the next window, exactly as
/// if it had been on the whole time. It is also what makes a jump past
/// several thresholds fire only the highest one.
#[derive(Debug)]
pub struct Notifier {
    /// The window this notifier watches, carried into its alerts.
    kind: UsageWindow,
    /// The enabled subset of [`NOTIFY_THRESHOLDS`].
    enabled: Vec<u8>,
    /// Thresholds already delivered (or passed) for the current window.
    fired: Vec<u8>,
    /// The `resets_at` of the window the fired state belongs to. `None` until
    /// a reading carries one.
    window: Option<Timestamp>,
    /// Whether a reading with a real percentage has been seen yet. The first
    /// one is the baseline (see [`Notifier::evaluate`]) and never alerts.
    baselined: bool,
}

impl Notifier {
    /// Builds a notifier for one window with the given enabled thresholds.
    pub fn new(kind: UsageWindow, enabled: &[u8]) -> Self {
        Notifier {
            kind,
            enabled: enabled.to_vec(),
            fired: Vec::new(),
            window: None,
            baselined: false,
        }
    }

    /// Records every threshold at or below `percent` as already delivered,
    /// without producing an alert. This is what the first real reading does:
    /// see [`Notifier::evaluate`].
    fn baseline(&mut self, percent: f64) {
        self.baselined = true;
        for threshold in NOTIFY_THRESHOLDS {
            if percent >= f64::from(threshold) && !self.fired.contains(&threshold) {
                self.fired.push(threshold);
            }
        }
    }

    /// Replaces the enabled set (a menu toggle). No fired state is discarded,
    /// so re-enabling a threshold that current usage is already past does not
    /// produce a spurious alert.
    pub fn set_enabled(&mut self, enabled: &[u8]) {
        if self.enabled != enabled {
            self.enabled = enabled.to_vec();
        }
    }

    /// Feeds the window's latest metric in and returns an alert to emit, if any.
    pub fn evaluate(&mut self, metric: Option<&Metric>) -> Option<UsageAlert> {
        let metric = metric?;
        let percent = metric.percent?;

        // A rollover is the only thing that re-arms. The comparison is against
        // the *previous* dated reading, so a reset time that creeps forward
        // by a second at a time never accumulates its way into a false
        // rollover; a reading with no reset time leaves the window as it was.
        if let Some(resets_at) = metric.resets_at {
            if self
                .window
                .is_some_and(|previous| !same_window(previous, resets_at))
            {
                self.fired.clear();
            }
            self.window = Some(resets_at);
        }

        // The startup baseline. Usage that was already past a threshold when
        // the tray started is not a crossing the tray witnessed, and
        // announcing it would mean every restart above 50% re-plays an old
        // alert (the reason nothing here needs to persist notification state
        // across runs: the first reading reconstructs it).
        if !self.baselined {
            self.baseline(percent);
            return None;
        }

        let alert = self
            .enabled
            .iter()
            .copied()
            .filter(|&threshold| {
                percent >= f64::from(threshold) && !self.fired.contains(&threshold)
            })
            .max()
            .map(|threshold| UsageAlert {
                window: self.kind.clone(),
                threshold,
                percent,
                resets_at: metric.resets_at,
                critical: config::is_critical(threshold),
                profile: None,
            });

        // Every threshold usage has passed counts as delivered — the lower
        // ones because the highest alert already covers them, the disabled
        // ones so that switching them on later stays quiet.
        for threshold in NOTIFY_THRESHOLDS {
            if percent >= f64::from(threshold) && !self.fired.contains(&threshold) {
                self.fired.push(threshold);
            }
        }

        alert
    }
}

/// Which usage window an alert is about — it decides the wording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsageWindow {
    /// The 5-hour session window.
    Session,
    /// The all-models weekly window.
    Weekly,
    /// A per-model weekly bucket, e.g. `Fable`.
    Scoped(String),
}

impl UsageWindow {
    /// The window as it reads inside a title: `session`, `weekly`,
    /// `Fable weekly`.
    fn name(&self) -> String {
        match self {
            UsageWindow::Session => "session".to_string(),
            UsageWindow::Weekly => "weekly".to_string(),
            UsageWindow::Scoped(name) => format!("{name} weekly"),
        }
    }

    /// The window as the subject of a sentence: `The 5-hour window`.
    fn phrase(&self) -> String {
        match self {
            UsageWindow::Session => "The 5-hour window".to_string(),
            UsageWindow::Weekly => "The weekly window".to_string(),
            UsageWindow::Scoped(name) => format!("The {name} weekly window"),
        }
    }

    /// A stable key for the window, for [`UsageAlert::slot`].
    fn slot(&self) -> String {
        match self {
            UsageWindow::Session => "session".to_string(),
            UsageWindow::Weekly => "weekly".to_string(),
            UsageWindow::Scoped(name) => format!("model:{name}"),
        }
    }
}

/// The "your usage window rolled over" notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetAlert {
    /// The window that rolled over.
    pub window: UsageWindow,
    /// The `resets_at` that came due.
    pub at: Timestamp,
    /// The profile it is about, when there is more than one.
    pub profile: Option<String>,
}

impl ResetAlert {
    pub fn summary(&self) -> String {
        "Claude usage tray".to_string()
    }

    pub fn body(&self) -> String {
        let body = match &self.window {
            UsageWindow::Session => "Session quota reset — fresh 5-hour window".to_string(),
            UsageWindow::Weekly => "Weekly quota reset — fresh week".to_string(),
            UsageWindow::Scoped(name) => format!("{name} weekly quota reset — fresh week"),
        };
        match &self.profile {
            Some(profile) => format!("{profile}: {body}"),
            None => body,
        }
    }
}

/// Pure state machine for the quota-reset notification.
///
/// It runs off the tray's own wall clock rather than off cache contents, so it
/// fires on time even when Claude Code is idle and nothing is refreshing the
/// cache — `resets_at` is an absolute timestamp, so no new data is needed to
/// know the window rolled over.
///
/// A reset only fires if the tray saw that `resets_at` while it was still in
/// the future. A window that had already expired when the tray first read the
/// cache (a stale cache from yesterday, say) is recorded as handled without
/// notifying: announcing "fresh window" for something that expired hours ago
/// would be noise at every startup.
#[derive(Debug, Default)]
pub struct ResetNotifier {
    /// A future reset we are waiting for.
    pending: Option<Timestamp>,
    /// The last `resets_at` already dealt with, fired or suppressed. Fires
    /// happen at most once per distinct value.
    handled: Option<Timestamp>,
}

impl ResetNotifier {
    /// Feeds in one window's `resets_at` and the current time, returning the
    /// deadline that just came due, if any. `enabled` is the user's
    /// `notify_on_reset` setting: when off, the crossing is still consumed
    /// (so switching it back on later cannot resurrect an old one), it just
    /// reports nothing.
    pub fn evaluate(
        &mut self,
        resets_at: Option<Timestamp>,
        now: Timestamp,
        enabled: bool,
    ) -> Option<Timestamp> {
        // A watched window comes due on the tray's own clock, whether or not
        // the cache still reports it. Consuming it here and not under
        // `resets_at` is what keeps a cache that went missing mid-window from
        // leaving a permanently-due deadline behind — which the poll loop
        // would busy-wait on.
        let fired = match self.pending {
            Some(at) if at <= now => {
                self.pending = None;
                self.handled = Some(at);
                enabled.then_some(at)
            }
            _ => None,
        };
        // Arm the next window. A `resets_at` already in the past that we never
        // watched (a stale cache at startup) arms nothing and fires nothing.
        if let Some(at) = resets_at
            && at > now
            && self.handled != Some(at)
        {
            self.pending = Some(at);
        }
        fired
    }

    /// The moment the poll loop must be awake by, if any, so the reset alert
    /// is not delayed by a long refresh interval.
    pub fn deadline(&self) -> Option<Timestamp> {
        self.pending
    }
}

/// One [`ResetNotifier`] per usage window the tray displays: the session, the
/// weekly, and each per-model bucket as it appears. Every window's rollover is
/// worth the same wall-clock treatment — a reset time seen once stays true no
/// matter how stale the cache gets.
#[derive(Debug, Default)]
pub struct ResetNotifiers {
    session: ResetNotifier,
    weekly: ResetNotifier,
    /// Keyed by bucket name (`Fable`, …). A bucket that vanishes from the
    /// cache keeps its notifier: a pending deadline must still be consumed
    /// when it comes due (see the busy-wait note in
    /// [`ResetNotifier::evaluate`]), and the map only ever holds a handful of
    /// model names.
    scoped: std::collections::HashMap<String, ResetNotifier>,
}

impl ResetNotifiers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds every window from `snapshot` through its notifier and returns
    /// the alerts that came due — at most one per window per crossing.
    pub fn evaluate(
        &mut self,
        snapshot: &UsageSnapshot,
        now: Timestamp,
        enabled: bool,
    ) -> Vec<ResetAlert> {
        let mut alerts = Vec::new();
        let session = snapshot.session.as_ref().and_then(|m| m.resets_at);
        if let Some(at) = self.session.evaluate(session, now, enabled) {
            alerts.push(ResetAlert {
                window: UsageWindow::Session,
                at,
                profile: None,
            });
        }
        let weekly = snapshot.weekly.as_ref().and_then(|m| m.resets_at);
        if let Some(at) = self.weekly.evaluate(weekly, now, enabled) {
            alerts.push(ResetAlert {
                window: UsageWindow::Weekly,
                at,
                profile: None,
            });
        }
        // First the buckets present in this snapshot (arming as needed) …
        for scoped in &snapshot.scoped {
            let notifier = self.scoped.entry(scoped.name.clone()).or_default();
            if let Some(at) = notifier.evaluate(scoped.metric.resets_at, now, enabled) {
                alerts.push(ResetAlert {
                    window: UsageWindow::Scoped(scoped.name.clone()),
                    at,
                    profile: None,
                });
            }
        }
        // … then any bucket the cache no longer mentions, so a deadline armed
        // earlier is still consumed (and announced) on time.
        for (name, notifier) in &mut self.scoped {
            if snapshot.scoped.iter().any(|scoped| &scoped.name == name) {
                continue;
            }
            if let Some(at) = notifier.evaluate(None, now, enabled) {
                alerts.push(ResetAlert {
                    window: UsageWindow::Scoped(name.clone()),
                    at,
                    profile: None,
                });
            }
        }
        alerts
    }

    /// The earliest pending deadline across every window, for [`poll_wait`].
    pub fn deadline(&self) -> Option<Timestamp> {
        let mut deadlines: Vec<Timestamp> = [self.session.deadline(), self.weekly.deadline()]
            .into_iter()
            .flatten()
            .collect();
        deadlines.extend(self.scoped.values().filter_map(ResetNotifier::deadline));
        deadlines.into_iter().min()
    }
}

/// The usage and reset notifiers for every profile the tray watches.
///
/// With one profile there is one pair, keyed by the empty name, and alerts
/// carry no profile: exactly the single-profile behaviour. With several, each
/// profile gets its own pair, so switching between profiles never looks like
/// usage dropping and rising again, and never re-fires an alert the profile
/// has already had. A profile that appears starts from its own baseline, as
/// the tray does at startup; one that disappears takes its state with it.
#[derive(Debug, Default)]
pub struct ProfileNotifiers {
    watches: std::collections::HashMap<String, Watch>,
}

/// One profile's notifiers: a usage [`Notifier`] per window, and the reset
/// ones.
#[derive(Debug)]
struct Watch {
    session: Notifier,
    weekly: Notifier,
    /// Keyed by bucket name (`Fable`, …), added as buckets appear.
    scoped: std::collections::HashMap<String, Notifier>,
    resets: ResetNotifiers,
}

impl Watch {
    fn new(thresholds: &[u8]) -> Self {
        Watch {
            session: Notifier::new(UsageWindow::Session, thresholds),
            weekly: Notifier::new(UsageWindow::Weekly, thresholds),
            scoped: std::collections::HashMap::new(),
            resets: ResetNotifiers::new(),
        }
    }

    /// Feeds every window in `reading` through its notifier. A window whose
    /// alerts are switched off is still fed, with no thresholds enabled, so
    /// it keeps track of what has been crossed: switching it on later stays
    /// quiet until the next crossing, as a re-enabled threshold does.
    fn usage_alerts(&mut self, reading: &UsageSnapshot, prefs: &NotifyPrefs) -> Vec<UsageAlert> {
        let enabled = |on: bool| if on { &prefs.thresholds[..] } else { &[] };
        let mut alerts = Vec::new();

        self.session.set_enabled(&prefs.thresholds);
        alerts.extend(self.session.evaluate(reading.session.as_ref()));

        self.weekly.set_enabled(enabled(prefs.weekly));
        alerts.extend(self.weekly.evaluate(reading.weekly.as_ref()));

        for scoped in &reading.scoped {
            let notifier = self
                .scoped
                .entry(scoped.name.clone())
                .or_insert_with(|| Notifier::new(UsageWindow::Scoped(scoped.name.clone()), &[]));
            notifier.set_enabled(enabled(prefs.models));
            alerts.extend(notifier.evaluate(Some(&scoped.metric)));
        }
        alerts
    }
}

impl ProfileNotifiers {
    pub fn new() -> Self {
        Self::default()
    }

    /// The readings to watch in `snapshot`: the snapshot itself with one
    /// profile, or each profile's own with several.
    fn readings(snapshot: &UsageSnapshot) -> Vec<(Option<&str>, &UsageSnapshot)> {
        if snapshot.profiles.is_empty() {
            vec![(None, snapshot)]
        } else {
            snapshot
                .profiles
                .iter()
                .map(|profile: &ProfileUsage| (Some(profile.name.as_str()), &profile.snapshot))
                .collect()
        }
    }

    /// Matches the watched set to `snapshot`'s profiles: adds a pair for a new
    /// profile and drops the pairs of profiles that are gone.
    fn sync(&mut self, snapshot: &UsageSnapshot, thresholds: &[u8]) {
        let readings = Self::readings(snapshot);
        self.watches.retain(|key, _| {
            readings
                .iter()
                .any(|(name, _)| name.unwrap_or_default() == key)
        });
        for (name, _) in readings {
            self.watches
                .entry(name.unwrap_or_default().to_string())
                .or_insert_with(|| Watch::new(thresholds));
        }
    }

    /// Feeds every profile's windows through its usage [`Notifier`]s.
    pub fn usage_alerts(
        &mut self,
        snapshot: &UsageSnapshot,
        prefs: &NotifyPrefs,
    ) -> Vec<UsageAlert> {
        self.sync(snapshot, &prefs.thresholds);
        let mut alerts = Vec::new();
        for (name, reading) in Self::readings(snapshot) {
            let Some(watch) = self.watches.get_mut(name.unwrap_or_default()) else {
                continue;
            };
            for mut alert in watch.usage_alerts(reading, prefs) {
                alert.profile = name.map(str::to_string);
                alerts.push(alert);
            }
        }
        alerts
    }

    /// Feeds every profile's windows through its [`ResetNotifiers`].
    pub fn reset_alerts(
        &mut self,
        snapshot: &UsageSnapshot,
        now: Timestamp,
        enabled: bool,
    ) -> Vec<ResetAlert> {
        let mut alerts = Vec::new();
        for (name, reading) in Self::readings(snapshot) {
            let Some(watch) = self.watches.get_mut(name.unwrap_or_default()) else {
                continue;
            };
            for mut alert in watch.resets.evaluate(reading, now, enabled) {
                alert.profile = name.map(str::to_string);
                alerts.push(alert);
            }
        }
        alerts
    }

    /// The earliest pending reset across every profile, for [`poll_wait`].
    pub fn deadline(&self) -> Option<Timestamp> {
        self.watches
            .values()
            .filter_map(|watch| watch.resets.deadline())
            .min()
    }
}

/// How long the poll loop should wait: the configured interval, cut short so
/// that a pending quota reset is handled the moment it comes due rather than
/// up to a full interval later.
///
/// A deadline that has already passed yields a zero wait; the loop then
/// immediately runs its next cycle, which consumes the crossing — so this
/// cannot spin, because the deadline is gone by the following iteration.
pub fn poll_wait(interval_secs: u64, deadline: Option<Timestamp>, now: Timestamp) -> Duration {
    let interval = Duration::from_secs(interval_secs);
    match deadline {
        Some(at) => {
            let secs = at.as_second() - now.as_second();
            let until = Duration::from_secs(u64::try_from(secs).unwrap_or(0));
            interval.min(until)
        }
        None => interval,
    }
}

/// The notification preferences the poll loop needs, shared with the menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotifyPrefs {
    /// Enabled usage thresholds.
    pub thresholds: Vec<u8>,
    /// Whether the quota-reset alert fires.
    pub on_reset: bool,
    /// Whether the thresholds also alert on the all-models weekly window.
    pub weekly: bool,
    /// Whether the thresholds also alert on each per-model weekly window.
    pub models: bool,
    /// The poll loop tracks time remaining in the visible forecast.
    pub show_usage_forecast: bool,
    pub concise_notifications: bool,
}

impl NotifyPrefs {
    fn from_config(config: &Config) -> Self {
        NotifyPrefs {
            thresholds: config.notify_thresholds.clone(),
            on_reset: config.notify_on_reset,
            weekly: config.notify_weekly,
            models: config.notify_models,
            show_usage_forecast: config.show_usage_forecast,
            concise_notifications: config.concise_notifications,
        }
    }
}

/// Shared handle to [`NotifyPrefs`]. A mutex rather than atomics because the
/// value is a list; it is held only for a clone or a store, never across I/O.
#[derive(Clone)]
pub struct NotifyHandle(Arc<Mutex<NotifyPrefs>>);

impl NotifyHandle {
    fn new(prefs: NotifyPrefs) -> Self {
        NotifyHandle(Arc::new(Mutex::new(prefs)))
    }

    /// Current preferences. A poisoned mutex (a panic while holding it) still
    /// yields usable data here — recovering beats taking the tray down over a
    /// notification setting.
    pub fn get(&self) -> NotifyPrefs {
        match self.0.lock() {
            Ok(prefs) => prefs.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn set(&self, prefs: NotifyPrefs) {
        match self.0.lock() {
            Ok(mut slot) => *slot = prefs,
            Err(poisoned) => *poisoned.into_inner() = prefs,
        }
    }
}

/// Shared slot holding the newest release the update checker has found, if
/// any: written by the checker thread, read by the menu on every build.
///
/// `None` is both "no check has succeeded" and "you are up to date" — the menu
/// draws nothing for either, and nothing else in the tray behaves differently
/// because of it. Poison-tolerant for the same reason as [`NotifyHandle`]: a
/// version banner is not worth taking the tray down for.
#[derive(Clone, Default)]
pub struct UpdateHandle(Arc<Mutex<Option<Update>>>);

impl UpdateHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// The release to advertise right now, if any.
    pub fn get(&self) -> Option<Update> {
        match self.0.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Records a found release.
    pub fn set(&self, update: Option<Update>) {
        match self.0.lock() {
            Ok(mut slot) => *slot = update,
            Err(poisoned) => *poisoned.into_inner() = update,
        }
    }
}

/// Shared slot holding the path of the *new* binary once the one this process
/// was started from has been replaced on disk: written by the poll loop (see
/// [`crate::binary`]), read by the menu on every build and by the click
/// handler that acts on it.
///
/// Same shape and the same reasoning as [`UpdateHandle`], one step further
/// along: that one means "there is a newer release to go and get", this one
/// means "the newer release is already installed and only a restart is
/// missing".
#[derive(Clone, Default)]
pub struct RestartHandle(Arc<Mutex<Option<PathBuf>>>);

impl RestartHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// The binary to restart into, if one has been installed under us.
    pub fn get(&self) -> Option<PathBuf> {
        match self.0.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Records the swapped-in binary's path.
    pub fn set(&self, path: Option<PathBuf>) {
        match self.0.lock() {
            Ok(mut slot) => *slot = path,
            Err(poisoned) => *poisoned.into_inner() = path,
        }
    }
}

/// Shared handle to the `Icon follows` choice: written by the menu, read by
/// the poll loop on every read. Poison-tolerant for the same reason as
/// [`NotifyHandle`].
#[derive(Clone)]
pub struct FollowsHandle(Arc<Mutex<IconFollows>>);

impl FollowsHandle {
    fn new(follows: IconFollows) -> Self {
        FollowsHandle(Arc::new(Mutex::new(follows)))
    }

    pub fn get(&self) -> IconFollows {
        match self.0.lock() {
            Ok(follows) => follows.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn set(&self, follows: IconFollows) {
        match self.0.lock() {
            Ok(mut slot) => *slot = follows,
            Err(poisoned) => *poisoned.into_inner() = follows,
        }
    }
}

/// Resolves the configured style plus the desktop's reported scheme into the
/// appearance the renderer takes.
///
/// The pinned monochrome styles are named for the *user's UI*: `mono-dark`
/// means "my desktop is dark", which is drawn with the light foreground.
/// `portal_dark` is only consulted for `mono-auto`, and is itself already the
/// dark-assuming fallback when the portal said nothing (see
/// the portal watcher’s `dark_ui_from_scheme`).
pub fn resolve_appearance(style: IconStyle, portal_dark: bool) -> IconAppearance {
    match style {
        IconStyle::Color => IconAppearance::Color,
        IconStyle::MonoAuto => IconAppearance::Mono {
            dark_ui: portal_dark,
        },
        IconStyle::MonoDark => IconAppearance::Mono { dark_ui: true },
        IconStyle::MonoLight => IconAppearance::Mono { dark_ui: false },
    }
}

/// The two inputs the icon appearance is resolved from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AppearanceState {
    style: IconStyle,
    /// Last value the portal watcher reported; the dark-assuming default holds
    /// until (and unless) it reports anything.
    portal_dark: bool,
}

/// Shared handle to the icon appearance: written by the menu (style changes)
/// and by the portal watcher thread (desktop theme changes), read by the tray
/// on every icon render. A mutex for the same reason as [`NotifyHandle`] — it
/// is held only for a copy or a store, never across I/O.
#[derive(Clone)]
pub struct AppearanceHandle(Arc<Mutex<AppearanceState>>);

impl AppearanceHandle {
    fn new(style: IconStyle) -> Self {
        AppearanceHandle(Arc::new(Mutex::new(AppearanceState {
            style,
            portal_dark: true,
        })))
    }

    fn with<R>(&self, f: impl FnOnce(&mut AppearanceState) -> R) -> R {
        match self.0.lock() {
            Ok(mut state) => f(&mut state),
            // A poisoned mutex must not take the tray down over an icon color.
            Err(poisoned) => f(&mut poisoned.into_inner()),
        }
    }

    /// The appearance to render with right now.
    pub fn resolved(&self) -> IconAppearance {
        self.with(|state| resolve_appearance(state.style, state.portal_dark))
    }

    /// Records the user's new choice; returns whether the rendered appearance
    /// actually changed (switching between two styles that resolve the same
    /// way needs no repaint).
    pub fn set_style(&self, style: IconStyle) -> bool {
        self.with(|state| {
            let before = resolve_appearance(state.style, state.portal_dark);
            state.style = style;
            resolve_appearance(style, state.portal_dark) != before
        })
    }

    /// Records what the portal reported; returns whether that changed the
    /// rendered appearance (it does not while a non-auto style is selected).
    pub fn set_portal_dark(&self, dark: bool) -> bool {
        self.with(|state| {
            let before = resolve_appearance(state.style, state.portal_dark);
            state.portal_dark = dark;
            resolve_appearance(state.style, dark) != before
        })
    }
}

/// Settings shared between the menu (which changes them) and the poll loop
/// (which reads the interval and the notification preferences every cycle, so
/// changes apply live).
pub struct Settings {
    /// Last-loaded/last-saved config file contents.
    config: Config,
    /// The interval the poll loop actually waits, in seconds. Shared so a
    /// radio-group change takes effect without restarting anything.
    interval: Arc<AtomicU64>,
    /// Notification preferences, shared the same way.
    notify: NotifyHandle,
    /// Which profile the icon follows, shared the same way.
    follows: FollowsHandle,
    /// Icon appearance, shared with the portal watcher thread too.
    appearance: AppearanceHandle,
    /// Whether the update checker may run, shared with its thread so that
    /// switching the setting off stops the *next* check without a restart.
    check_updates: Arc<AtomicBool>,
    /// Whether the poll loop may spawn `claude -p "/usage"` to refresh the
    /// app-cache usage blob; shared the same way so a toggle applies live.
    cli_refresh: Arc<AtomicBool>,
    /// The release the update checker found, if any.
    update: UpdateHandle,
    /// The replacement binary, once one has been installed under this process.
    restart: RestartHandle,
    /// True when `CLAUDE_TRAY_POLL_SECS` is set to a usable value. The radio
    /// group then still persists the user's choice, but the effective interval
    /// stays the environment's.
    env_locked: bool,
}

impl Settings {
    /// Builds the shared settings from the loaded config and the environment
    /// override, returning the handle the poll loop reads.
    pub fn new(config: Config, env_secs: Option<u64>) -> Self {
        let effective = env_secs.unwrap_or(config.refresh_secs);
        let notify = NotifyHandle::new(NotifyPrefs::from_config(&config));
        let follows = FollowsHandle::new(config.icon_follows.clone());
        let appearance = AppearanceHandle::new(config.icon_style);
        let check_updates = Arc::new(AtomicBool::new(config.check_updates));
        let cli_refresh = Arc::new(AtomicBool::new(config.cli_refresh));
        Settings {
            config,
            interval: Arc::new(AtomicU64::new(effective)),
            notify,
            follows,
            appearance,
            check_updates,
            cli_refresh,
            update: UpdateHandle::new(),
            restart: RestartHandle::new(),
            env_locked: env_secs.is_some(),
        }
    }

    /// Handle for the poll loop; `load` it once per cycle.
    pub fn interval_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.interval)
    }

    /// Handle for the poll loop; `get` it once per cycle.
    pub fn notify_handle(&self) -> NotifyHandle {
        self.notify.clone()
    }

    /// Handle for the poll loop; `get` it on every read.
    pub fn follows_handle(&self) -> FollowsHandle {
        self.follows.clone()
    }

    /// Handle for the portal watcher thread (and for the poll loop, which
    /// needs nothing from it beyond keeping it alive).
    pub fn appearance_handle(&self) -> AppearanceHandle {
        self.appearance.clone()
    }

    /// Handle for the update-checker thread; `load` it before every check so
    /// switching the setting off takes effect without a restart.
    pub fn check_updates_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.check_updates)
    }

    /// The flag the poll loop reads before spawning a CLI usage refresh.
    pub fn cli_refresh_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cli_refresh)
    }

    /// Handle for the update-checker thread (which writes it) — the menu reads
    /// the same slot through the tray's own copy.
    pub fn update_handle(&self) -> UpdateHandle {
        self.update.clone()
    }

    /// Handle for the poll loop, which watches the binary on disk and writes
    /// the replacement's path here — the menu reads the same slot through the
    /// tray's own copy.
    pub fn restart_handle(&self) -> RestartHandle {
        self.restart.clone()
    }
}

/// The host capabilities the menu is drawn from.
///
/// Probed fresh on every menu build (all three checks are cheap: a
/// `create_dir_all` plus one tiny file, and two `stat`s), so fixing a
/// permissions problem un-grays the entries without restarting the tray. Taken
/// as a parameter by [`TrayCore::menu_with`] rather than read inside it, which
/// is what lets the row model be unit-tested without touching the real home
/// directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuEnv {
    /// Whether the config file can actually be written. Everything that
    /// persists a setting renders grayed when it cannot.
    pub can_persist: bool,
    /// Whether the platform's autostart mechanism is usable.
    pub autostart_available: bool,
    /// Whether autostart is currently on, read from the platform rather than
    /// from the config mirror: the entry is the thing the session manager acts
    /// on, and the user may have removed it behind our back.
    pub autostart_enabled: bool,
}

impl MenuEnv {
    /// Asks the config file and the platform's autostart backend.
    pub fn probe() -> Self {
        MenuEnv {
            can_persist: config::is_writable(),
            autostart_available: crate::platform::autostart::is_available(),
            autostart_enabled: crate::platform::autostart::is_enabled(),
        }
    }
}

/// The portable half of the tray: the latest snapshot, the settings, and a
/// channel back to the poll loop.
///
/// Platform backends own one of these and do three things with it: render its
/// [`icons`](TrayCore::icons) and [`tooltip`](TrayCore::tooltip), map its
/// [`menu`](TrayCore::menu) onto the native menu API, and hand user input back
/// through [`activate`](TrayCore::activate), [`select`](TrayCore::select) and
/// [`clicked`](TrayCore::clicked). No decision lives in a backend.
pub struct TrayCore {
    pub snapshot: UsageSnapshot,
    settings: Settings,
    wake: Sender<Wake>,
}

impl TrayCore {
    pub fn new(snapshot: UsageSnapshot, settings: Settings, wake: Sender<Wake>) -> Self {
        TrayCore {
            snapshot,
            settings,
            wake,
        }
    }

    fn send(&self, wake: Wake) {
        // A closed channel means the poll loop is already gone; there is
        // nothing useful to do about it and panicking would kill the tray.
        let _ = self.wake.send(wake);
    }

    /// The icon pixmaps for the current snapshot and appearance.
    pub fn icons(&self) -> Vec<crate::icon::IconImage> {
        crate::icon::render_icons(&self.snapshot, self.settings.appearance.resolved())
    }

    /// The appearance [`icons`](TrayCore::icons) would render with right now.
    ///
    /// Backends do not choose an appearance — this is the resolved user
    /// setting — but a backend may need to *know* which one it is: the macOS
    /// one marks the status item as an AppKit template image (so the system
    /// tints it for the menu bar) only when the user asked for monochrome,
    /// because a template image throws the severity colors away.
    #[cfg(any(target_os = "macos", test))]
    pub fn appearance(&self) -> crate::icon::IconAppearance {
        self.settings.appearance.resolved()
    }

    /// The tooltip mirrors the menu’s usage rows.
    pub fn tooltip(&self) -> String {
        tooltip_text(
            &self.snapshot,
            Timestamp::now(),
            self.settings.config.show_usage_forecast,
        )
    }

    pub fn clicked(&self) {
        self.send(Wake::ShowStatus);
    }

    /// Radio-group handler: persist the chosen interval and, unless the
    /// environment overrides it, apply it to the running poll loop.
    fn select_refresh(&mut self, index: usize) {
        let Some(&secs) = REFRESH_CHOICES.get(index) else {
            // The index comes from the menu host; an out-of-range one is not
            // worth crashing over.
            return;
        };
        if self.settings.config.refresh_secs == secs {
            return;
        }
        self.settings.config.refresh_secs = secs;
        config::save(&self.settings.config);
        if !self.settings.env_locked {
            self.settings.interval.store(secs, Ordering::Relaxed);
            self.send(Wake::IntervalChanged);
        }
    }

    /// Radio-group handler: persist the chosen icon style and repaint. The
    /// appearance is shared state, so pushing a property update (via the wake)
    /// is all the poll loop has to do.
    fn select_icon_style(&mut self, index: usize) {
        let Some(&style) = IconStyle::ALL.get(index) else {
            // Out-of-range index from the menu host: nothing to crash over.
            return;
        };
        if self.settings.config.icon_style == style {
            return;
        }
        self.settings.config.icon_style = style;
        config::save(&self.settings.config);
        if self.settings.appearance.set_style(style) {
            self.send(Wake::AppearanceChanged);
        }
    }

    /// Radio-group handler for `Icon follows`. The options are the two modes
    /// followed by the profiles in the order the menu listed them, which is
    /// the order of the current snapshot's profiles.
    fn select_icon_follows(&mut self, index: usize) {
        let follows = match index {
            0 => IconFollows::Recent,
            1 => IconFollows::Highest,
            _ => match self.snapshot.profiles.get(index - 2) {
                Some(profile) => IconFollows::Profile(profile.name.clone()),
                // The profile list changed under an open menu: ignore.
                None => return,
            },
        };
        if self.settings.config.icon_follows == follows {
            return;
        }
        self.settings.config.icon_follows = follows.clone();
        config::save(&self.settings.config);
        self.settings.follows.set(follows);
        self.send(Wake::IconFollowsChanged);
    }

    /// The `Icon follows` option that is selected. A profile name that no
    /// longer exists shows as "Most recent", which is what it behaves as.
    fn icon_follows_choice(&self) -> usize {
        match &self.settings.config.icon_follows {
            IconFollows::Recent => 0,
            IconFollows::Highest => 1,
            IconFollows::Profile(name) => self
                .snapshot
                .profiles
                .iter()
                .position(|profile| &profile.name == name)
                .map_or(0, |index| index + 2),
        }
    }

    /// Checkbox handler: flip the platform's autostart entry, then mirror the
    /// new state into the config file. If writing the entry failed, nothing is
    /// recorded and the checkbox stays where it was.
    fn toggle_launch_at_login(&mut self) {
        let wanted = !crate::platform::autostart::is_enabled();
        if !crate::platform::autostart::set_enabled(wanted) {
            return;
        }
        self.settings.config.launch_at_login = wanted;
        config::save(&self.settings.config);
    }

    /// Persists a changed config and republishes the notification preferences
    /// to the poll loop, waking it so the change is live immediately.
    fn apply_notify_change(&mut self) {
        config::save(&self.settings.config);
        self.settings
            .notify
            .set(NotifyPrefs::from_config(&self.settings.config));
        self.send(Wake::NotifyChanged);
    }

    /// Checkbox handler for one usage threshold.
    fn toggle_threshold(&mut self, threshold: u8) {
        let enabled = !self.settings.config.notifies_at(threshold);
        self.settings.config.set_notifies_at(threshold, enabled);
        self.apply_notify_change();
    }

    /// Checkbox handler for the quota-reset alert.
    fn toggle_notify_on_reset(&mut self) {
        self.settings.config.notify_on_reset = !self.settings.config.notify_on_reset;
        self.apply_notify_change();
    }

    /// Checkbox handler for the weekly-window usage alerts.
    fn toggle_notify_weekly(&mut self) {
        self.settings.config.notify_weekly = !self.settings.config.notify_weekly;
        self.apply_notify_change();
    }

    /// Checkbox handler for the per-model weekly usage alerts.
    fn toggle_notify_models(&mut self) {
        self.settings.config.notify_models = !self.settings.config.notify_models;
        self.apply_notify_change();
    }

    fn toggle_cli_refresh(&mut self) {
        let enabled = !self.settings.config.cli_refresh;
        self.settings.config.cli_refresh = enabled;
        config::save(&self.settings.config);
        self.settings.cli_refresh.store(enabled, Ordering::Relaxed);
        self.send(Wake::CliRefreshChanged);
    }

    fn toggle_check_updates(&mut self) {
        let enabled = !self.settings.config.check_updates;
        self.settings.config.check_updates = enabled;
        config::save(&self.settings.config);
        self.settings
            .check_updates
            .store(enabled, Ordering::Relaxed);
    }

    /// Runs the action behind a menu row. Called by the backend from whatever
    /// thread its menu callbacks arrive on, so everything here is either
    /// in-memory or a small config write — the two slow things (the hook
    /// install and the cache re-read) are deferred to the poll loop through a
    /// [`Wake`].
    pub fn activate(&mut self, action: &MenuAction) {
        match action {
            MenuAction::InstallHook => self.send(Wake::InstallHook),
            // `xdg-open` (or its platform equivalent) is spawned and never
            // waited on, so a slow browser cannot block the callback thread.
            MenuAction::OpenUrl(url) => crate::update::open_url(url),
            MenuAction::Refresh => self.send(Wake::Refresh),
            MenuAction::Quit => self.send(Wake::Quit),
            MenuAction::ToggleLaunchAtLogin => self.toggle_launch_at_login(),
            MenuAction::ToggleThreshold(threshold) => self.toggle_threshold(*threshold),
            MenuAction::ToggleNotifyOnReset => self.toggle_notify_on_reset(),
            MenuAction::ToggleNotifyWeekly => self.toggle_notify_weekly(),
            MenuAction::ToggleNotifyModels => self.toggle_notify_models(),
            MenuAction::ToggleCheckUpdates => self.toggle_check_updates(),
            MenuAction::ToggleCliRefresh => self.toggle_cli_refresh(),
            MenuAction::ToggleUsageForecast => {
                self.settings.config.show_usage_forecast =
                    !self.settings.config.show_usage_forecast;
                self.apply_notify_change();
            }
            MenuAction::ToggleConciseNotifications => {
                self.settings.config.concise_notifications =
                    !self.settings.config.concise_notifications;
                self.apply_notify_change();
            }
            MenuAction::ShowStatus => self.clicked(),
            MenuAction::RestartToUpdate => self.restart_to_update(),
        }
    }

    /// The `Restart to update` row: start the *new* binary with the `restart`
    /// subcommand and carry on.
    ///
    /// There is deliberately no in-process shutdown path here. The child runs
    /// exactly what a user typing `claude-usage-tray restart` would run: it
    /// finds this process through the lock file's PID, signals it, waits for
    /// the lock to come free, and starts the replacement. Doing it that way
    /// means the menu row and the command line cannot drift apart, and the
    /// old process needs no special handling of its own — it just gets a
    /// `SIGTERM` like any other.
    ///
    /// The child is spawned and watched from a worker thread: menu callbacks
    /// must stay fast, and the watcher is what reaps the child and reports a
    /// failure that happens while this process is still alive to report it.
    /// (Failures after this process is SIGTERM'd are the child's own to
    /// report.) The toast itself is emitted by main.rs, keeping this module
    /// side-effect free.
    fn restart_to_update(&self) {
        let Some(exe) = self.settings.restart.get() else {
            // The row is only drawn when the slot is full; a click that races
            // it losing its value has nothing to do.
            return;
        };
        std::thread::spawn(move || {
            // The toast goes out before the stderr line, and the stderr write
            // cannot panic: under `--foreground` the reader on that pipe may
            // already be gone, and a panicking write would take the toast with
            // it.
            use std::io::Write as _;
            match crate::instance::spawn_watched(&exe, crate::RESTART_COMMAND) {
                Ok(child) => watch_restart(child, |body| {
                    crate::notify_restart_failure(&body);
                    let _ = writeln!(
                        std::io::stderr(),
                        "claude-usage-tray: restart to update failed: {body}"
                    );
                }),
                Err(err) => {
                    let body = format!("could not start the new binary: {err}");
                    crate::notify_restart_failure(&body);
                    let _ = writeln!(
                        std::io::stderr(),
                        "claude-usage-tray: restart to update failed: {body}"
                    );
                }
            }
        });
    }

    /// Runs a radio-group selection.
    pub fn select(&mut self, group: RadioGroup, index: usize) {
        match group {
            RadioGroup::RefreshInterval => self.select_refresh(index),
            RadioGroup::IconStyle => self.select_icon_style(index),
            RadioGroup::IconFollows => self.select_icon_follows(index),
        }
    }

    /// The menu as the user should see it right now.
    pub fn menu(&self) -> Vec<MenuRow> {
        self.menu_with(Timestamp::now(), MenuEnv::probe())
    }

    /// The menu for an explicit clock and host capability set, so every row can
    /// be pinned by a test.
    pub fn menu_with(&self, now: Timestamp, env: MenuEnv) -> Vec<MenuRow> {
        let mut rows = Vec::new();
        let show_forecast = self.settings.config.show_usage_forecast;
        if self.snapshot.profiles.is_empty() {
            rows.extend(
                info_lines(&self.snapshot, now, show_forecast)
                    .into_iter()
                    .map(MenuRow::info),
            );
        } else {
            // One section per profile, each under its own heading.
            for (index, profile) in self.snapshot.profiles.iter().enumerate() {
                if index > 0 {
                    rows.push(MenuRow::Separator);
                }
                rows.push(MenuRow::info(profile_heading(profile)));
                rows.extend(
                    info_lines(&profile.snapshot, now, show_forecast)
                        .into_iter()
                        .map(MenuRow::info),
                );
            }
        }
        if shows_install_item(&self.snapshot) {
            // The one enabled row in the no-data state: everything else here
            // is a label, and a first-run user needs exactly one thing to do.
            rows.push(MenuRow::action("Install hook", MenuAction::InstallHook));
        }
        rows.push(MenuRow::Separator);
        if self.settings.restart.get().is_some() {
            // Deliberately *instead of* the update row and not alongside it: a
            // new version already sitting on disk outranks a link to go and
            // download one, and two update rows in a five-row menu would be a
            // puzzle rather than an offer.
            rows.push(MenuRow::action(
                RESTART_TO_UPDATE_LABEL,
                MenuAction::RestartToUpdate,
            ));
        } else if let Some(update) = self.settings.update.get() {
            // Enabled, unlike the three info rows above it: this one does
            // something.
            rows.push(MenuRow::action(
                update.label(),
                MenuAction::OpenUrl(update.url.clone()),
            ));
        }
        rows.push(self.settings_menu(env));
        if cfg!(target_os = "macos")
            && (show_forecast || self.settings.config.concise_notifications)
        {
            rows.push(MenuRow::action(
                "Show usage summary",
                MenuAction::ShowStatus,
            ));
        }
        rows.extend([
            MenuRow::action("Check for new data", MenuAction::Refresh),
            MenuRow::action("Quit", MenuAction::Quit),
        ]);
        rows
    }

    /// The `Notifications` sub-submenu. `enabled` is the capability probe
    /// result: with an unwritable config directory every toggle here would
    /// silently fail to persist, so they render grayed instead.
    fn notifications_menu(&self, enabled: bool) -> MenuRow {
        let mut rows: Vec<MenuRow> = NOTIFY_THRESHOLDS
            .iter()
            .map(|&threshold| MenuRow::Check {
                label: format!("At {threshold}%"),
                action: MenuAction::ToggleThreshold(threshold),
                checked: self.settings.config.notifies_at(threshold),
                enabled,
            })
            .collect();
        rows.push(MenuRow::Separator);
        rows.push(MenuRow::Check {
            label: "Alerts for weekly".into(),
            action: MenuAction::ToggleNotifyWeekly,
            checked: self.settings.config.notify_weekly,
            enabled,
        });
        rows.push(MenuRow::Check {
            label: "Alerts for custom models".into(),
            action: MenuAction::ToggleNotifyModels,
            checked: self.settings.config.notify_models,
            enabled,
        });
        rows.push(MenuRow::Separator);
        rows.push(MenuRow::Check {
            label: "When quota resets".into(),
            action: MenuAction::ToggleNotifyOnReset,
            checked: self.settings.config.notify_on_reset,
            enabled,
        });
        MenuRow::SubMenu {
            label: "Notifications".into(),
            rows,
        }
    }

    /// The `Settings` submenu.
    fn settings_menu(&self, env: MenuEnv) -> MenuRow {
        let can_persist = env.can_persist;
        let mut rows: Vec<MenuRow> = vec![
            MenuRow::Check {
                label: "Launch at login".into(),
                action: MenuAction::ToggleLaunchAtLogin,
                checked: env.autostart_enabled,
                enabled: env.autostart_available,
            },
            MenuRow::Separator,
            self.notifications_menu(can_persist),
            MenuRow::Separator,
            MenuRow::info("Refresh interval"),
            MenuRow::Radio {
                group: RadioGroup::RefreshInterval,
                selected: self.settings.config.refresh_choice(),
                options: REFRESH_CHOICES
                    .iter()
                    .map(|secs| RadioOption {
                        label: format!("{secs} s"),
                        enabled: can_persist,
                    })
                    .collect(),
            },
            MenuRow::Separator,
            MenuRow::info("Icon style"),
            MenuRow::Radio {
                group: RadioGroup::IconStyle,
                selected: self.settings.config.icon_style.choice(),
                options: IconStyle::ALL
                    .iter()
                    .map(|style| RadioOption {
                        label: style.label().to_string(),
                        enabled: can_persist,
                    })
                    .collect(),
            },
        ];
        if self.settings.env_locked {
            // Without this the radio group would look broken: the choice is
            // saved, but the tray keeps polling at the environment's cadence.
            rows.push(MenuRow::info(format!(
                "(CLAUDE_TRAY_POLL_SECS={} is in effect)",
                self.settings.interval.load(Ordering::Relaxed)
            )));
        }
        if self.snapshot.profiles.len() > 1 {
            // Only meaningful, and only shown, with more than one profile.
            let mut options = vec!["Most recent".to_string(), "Highest usage".to_string()];
            options.extend(
                self.snapshot
                    .profiles
                    .iter()
                    .map(|profile| format!("\"{}\" profile", profile.name)),
            );
            rows.extend([
                MenuRow::Separator,
                MenuRow::info("Icon follows"),
                MenuRow::Radio {
                    group: RadioGroup::IconFollows,
                    selected: self.icon_follows_choice(),
                    options: options
                        .into_iter()
                        .map(|label| RadioOption {
                            label,
                            enabled: can_persist,
                        })
                        .collect(),
                },
            ]);
        }
        rows.push(MenuRow::Separator);
        rows.push(MenuRow::Check {
            label: "Check for updates".into(),
            action: MenuAction::ToggleCheckUpdates,
            // Grayed with the rest of the persisted settings: a toggle that
            // cannot be written would silently revert on restart.
            checked: self.settings.config.check_updates,
            enabled: can_persist,
        });
        rows.push(MenuRow::Check {
            label: "Refresh usage via Claude CLI".into(),
            action: MenuAction::ToggleCliRefresh,
            checked: self.settings.config.cli_refresh,
            enabled: can_persist,
        });
        rows.push(MenuRow::Check {
            label: "Show usage forecast".into(),
            action: MenuAction::ToggleUsageForecast,
            checked: self.settings.config.show_usage_forecast,
            enabled: can_persist,
        });
        rows.push(MenuRow::Check {
            label: "Use concise notifications".into(),
            action: MenuAction::ToggleConciseNotifications,
            checked: self.settings.config.concise_notifications,
            enabled: can_persist,
        });
        MenuRow::SubMenu {
            label: "Settings".into(),
            rows,
        }
    }
}

/// Reaps the restart child on the current (worker) thread and hands its last
/// words to `report` only when it failed *and nobody has told the user yet*.
/// Success needs no message (the child is about to SIGTERM this process),
/// and [`crate::EXIT_RESTART_REPORTED`] means the child already raised the
/// toast itself — reporting again here would show the same failure twice.
fn watch_restart(child: std::process::Child, report: impl FnOnce(String) + Send + 'static) {
    match child.wait_with_output() {
        Ok(output) if output.status.success() => {}
        Ok(output) if output.status.code() == Some(crate::EXIT_RESTART_REPORTED) => {}
        Ok(output) => report(restart_failure_body(&String::from_utf8_lossy(
            &output.stderr,
        ))),
        Err(err) => report(format!("could not observe the restart: {err}")),
    }
}

/// The toast body for a failed restart: the child's last diagnostic line,
/// stripped of the program-name prefix stderr lines carry.
fn restart_failure_body(stderr: &str) -> String {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| {
            line.strip_prefix("claude-usage-tray: ")
                .unwrap_or(line)
                .to_string()
        })
        .unwrap_or_else(|| "the restart command failed without saying why".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::SnapshotState;

    fn ts(secs: i64) -> Timestamp {
        Timestamp::from_second(secs).expect("valid timestamp")
    }

    // 2023-11-14 22:13:20 UTC (a Tuesday)
    const BASE: i64 = 1_700_000_000;

    fn metric(percent: Option<f64>, resets_at: Option<i64>) -> Metric {
        Metric {
            percent,
            resets_at: resets_at.map(ts),
        }
    }

    fn snapshot(state: SnapshotState, written_at: Option<i64>) -> UsageSnapshot {
        UsageSnapshot {
            session: None,
            weekly: None,
            written_at: written_at.map(ts),
            state,
            ..UsageSnapshot::default()
        }
    }

    #[test]
    fn reset_suffix_past_is_dropped() {
        // A reset in the past means the window already rolled over; the
        // readers zeroed its percentage and the suffix says nothing.
        assert_eq!(reset_suffix(ts(BASE - 1), ts(BASE)), None);
        assert_eq!(reset_suffix(ts(BASE), ts(BASE)), None);
    }

    #[test]
    fn reset_suffix_under_a_minute_avoids_zero_minutes() {
        assert_eq!(
            reset_suffix(ts(BASE + 30), ts(BASE)).as_deref(),
            Some("resets in <1 min")
        );
    }

    #[test]
    fn reset_suffix_minutes() {
        assert_eq!(
            reset_suffix(ts(BASE + 1000), ts(BASE)).as_deref(),
            Some("resets in 16 min")
        );
    }

    #[test]
    fn reset_suffix_hours_are_rounded() {
        assert_eq!(
            reset_suffix(ts(BASE + 12 * 3600), ts(BASE)).as_deref(),
            Some("resets in 12 h")
        );
        // 11 h 40 min reads better as "12 h" than as "11 h".
        assert_eq!(
            reset_suffix(ts(BASE + 12 * 3600 - 1200), ts(BASE)).as_deref(),
            Some("resets in 12 h")
        );
    }

    #[test]
    fn reset_suffix_days_beyond_two() {
        assert_eq!(
            reset_suffix(ts(BASE + 3 * 86_400), ts(BASE)).as_deref(),
            Some("resets in 3 d")
        );
    }

    #[test]
    fn session_line_with_percent_and_reset() {
        let m = metric(Some(42.0), Some(BASE + 1000));
        assert_eq!(
            session_line(Some(&m), ts(BASE), false),
            "Session: 42% · resets in 16 min"
        );
    }

    #[test]
    fn session_line_rounds_fractional_percent() {
        let m = metric(Some(61.5), Some(BASE + 1000));
        assert_eq!(
            session_line(Some(&m), ts(BASE), false),
            "Session: 62% · resets in 16 min"
        );
    }

    #[test]
    fn session_line_without_reset_omits_reset_clause() {
        let m = metric(Some(42.0), None);
        assert_eq!(session_line(Some(&m), ts(BASE), false), "Session: 42%");
    }

    #[test]
    fn session_line_without_percent_uses_dash() {
        let m = metric(None, Some(BASE + 1000));
        assert_eq!(
            session_line(Some(&m), ts(BASE), false),
            "Session: — · resets in 16 min"
        );
    }

    #[test]
    fn session_line_drops_the_suffix_once_the_reset_has_passed() {
        // A stale cache keeps reporting the old window: percentage already
        // zeroed by the readers, countdown gone rather than counting up.
        let m = metric(Some(0.0), Some(BASE - 3600));
        assert_eq!(session_line(Some(&m), ts(BASE), false), "Session: 0%");
    }

    #[test]
    fn session_line_absent_metric_is_no_data() {
        assert_eq!(session_line(None, ts(BASE), false), "Session: no data");
    }

    #[test]
    fn weekly_line_uses_weekly_label() {
        let m = metric(Some(61.0), Some(BASE + 12 * 3600));
        assert_eq!(
            weekly_line(Some(&m), ts(BASE), false),
            "Weekly: 61% · resets in 12 h"
        );
    }

    #[test]
    fn status_line_missing_says_the_hook_is_not_installed() {
        let s = snapshot(SnapshotState::Missing, None);
        assert_eq!(status_line(&s, ts(BASE)), "⚠ Hook not installed — no data");
    }

    #[test]
    fn the_install_item_follows_the_hook_not_the_merged_state() {
        // No data at all: the classic first-run state.
        assert!(shows_install_item(&snapshot(SnapshotState::Missing, None)));
        // Hook installed and reporting: no item.
        assert!(!shows_install_item(&snapshot(
            SnapshotState::Fresh,
            Some(BASE - 30)
        )));
        assert!(!shows_install_item(&snapshot(
            SnapshotState::Stale,
            Some(BASE - 7200)
        )));
        // App-cache data made the snapshot Fresh, but the hook is still not
        // installed — the item must survive, or the user never finds out the
        // tray could be fresher.
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        s.hook_missing = true;
        assert!(shows_install_item(&s));
    }

    fn fable(percent: f64, resets_at: Option<i64>) -> crate::appcache::ScopedMetric {
        crate::appcache::ScopedMetric {
            name: "Fable".to_string(),
            metric: metric(Some(percent), resets_at),
        }
    }

    #[test]
    fn scoped_line_reads_like_the_weekly_line() {
        let line = scoped_line(
            &fable(71.0, Some(BASE + 12 * 3600)),
            Some(ts(BASE - 30)),
            ts(BASE),
            false,
        );
        assert_eq!(line, "Fable weekly: 71% · resets in 12 h");
    }

    #[test]
    fn scoped_line_admits_its_age_past_an_hour() {
        let line = scoped_line(
            &fable(71.0, Some(BASE + 12 * 3600)),
            Some(ts(BASE - 2 * 3600)),
            ts(BASE),
            false,
        );
        assert_eq!(line, "Fable weekly: 71% · resets in 12 h · as of 2 h ago");
    }

    #[test]
    fn scoped_line_under_an_hour_carries_no_age_suffix() {
        let line = scoped_line(
            &fable(71.0, Some(BASE + 12 * 3600)),
            Some(ts(BASE - 1800)),
            ts(BASE),
            false,
        );
        assert!(!line.contains("as of"), "{line}");
    }

    #[test]
    fn tooltip_lists_scoped_rows_between_weekly_and_status() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        s.session = Some(metric(Some(32.0), Some(BASE + 1000)));
        s.weekly = Some(metric(Some(33.0), Some(BASE + 12 * 3600)));
        s.scoped = vec![fable(71.0, Some(BASE + 12 * 3600))];
        s.scoped_fetched_at = Some(ts(BASE - 30));
        let tooltip = tooltip_text(&s, ts(BASE), false);
        let lines: Vec<&str> = tooltip.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[1].starts_with("Weekly:"), "{tooltip}");
        assert_eq!(lines[2], "Fable weekly: 71% · resets in 12 h");
        assert!(lines[3].starts_with("Updated"), "{tooltip}");
    }

    fn summary_prefs(show_usage_forecast: bool, concise_notifications: bool) -> NotifyPrefs {
        NotifyPrefs {
            show_usage_forecast,
            concise_notifications,
            ..prefs(&[])
        }
    }

    #[test]
    fn status_message_reports_scoped_usage_without_primary_windows() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE));
        s.scoped = vec![fable(71.0, Some(BASE + 12 * 3600))];
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(true, false)),
            "You've used 71% of your Fable weekly limit (resets in 12 h)."
        );
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(true, true)),
            "Fable weekly: 71%, resets in 12h."
        );
    }

    #[test]
    fn status_message_appends_a_sentence_per_scoped_row() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        s.session = Some(metric(Some(32.0), Some(BASE + 1000)));
        s.weekly = Some(metric(Some(33.0), Some(BASE + 12 * 3600)));
        s.scoped = vec![fable(71.0, Some(BASE + 12 * 3600))];
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "You've used 32% of your 5-hour session (resets in 16 min) and 33% \
             of your weekly limit (resets in 12 h). You've used 71% of your \
             Fable weekly limit (resets in 12 h)."
        );
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(true, true)),
            "Session: 32%, resets in 16m.\nWeekly: 33%, resets in 12h.\nFable weekly: 71%, resets in 12h.\nSession: on pace.\nWeekly: on pace."
        );
    }

    #[test]
    fn snapshot_changed_sees_scoped_rows_and_hook_presence() {
        let base = snapshot(SnapshotState::Fresh, Some(BASE - 30));

        let mut with_scoped = base.clone();
        with_scoped.scoped = vec![fable(71.0, None)];
        assert!(snapshot_changed(&base, &with_scoped));

        let mut moved = with_scoped.clone();
        moved.scoped = vec![fable(72.0, None)];
        assert!(snapshot_changed(&with_scoped, &moved));

        let mut hookless = base.clone();
        hookless.hook_missing = true;
        assert!(snapshot_changed(&base, &hookless));

        assert!(!snapshot_changed(&base, &base.clone()));
    }

    #[test]
    fn status_line_stale_under_an_hour_counts_minutes() {
        // Stale starts at 10 minutes, so this is the shortest gap the branch
        // ever has to describe.
        let s = snapshot(SnapshotState::Stale, Some(BASE - 11 * 60));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "⚠ Claude Code CLI last reported 11 min ago"
        );
        let s = snapshot(SnapshotState::Stale, Some(BASE - 59 * 60));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "⚠ Claude Code CLI last reported 59 min ago"
        );
    }

    #[test]
    fn status_line_stale_switches_to_hours_at_one_hour() {
        let s = snapshot(SnapshotState::Stale, Some(BASE - 3600));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "⚠ Claude Code CLI last reported 1 h ago"
        );
        let s = snapshot(SnapshotState::Stale, Some(BASE - 12 * 3600));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "⚠ Claude Code CLI last reported 12 h ago"
        );
    }

    #[test]
    fn status_line_stale_rounds_hours_to_the_nearest() {
        // 1 h 45 min is "2 h", not "1 h".
        let s = snapshot(SnapshotState::Stale, Some(BASE - (3600 + 45 * 60)));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "⚠ Claude Code CLI last reported 2 h ago"
        );
        // ...and 1 h 10 min still rounds down.
        let s = snapshot(SnapshotState::Stale, Some(BASE - (3600 + 10 * 60)));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "⚠ Claude Code CLI last reported 1 h ago"
        );
    }

    #[test]
    fn status_line_stale_switches_to_days_at_forty_eight_hours() {
        // 47 h stays in hours; 48 h is the first "2 d".
        let s = snapshot(SnapshotState::Stale, Some(BASE - 47 * 3600));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "⚠ Claude Code CLI last reported 47 h ago"
        );
        let s = snapshot(SnapshotState::Stale, Some(BASE - 48 * 3600));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "⚠ Claude Code CLI last reported 2 d ago"
        );
        let s = snapshot(SnapshotState::Stale, Some(BASE - 9 * 86_400));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "⚠ Claude Code CLI last reported 9 d ago"
        );
    }

    #[test]
    fn status_line_stale_without_a_timestamp_just_says_stale() {
        let s = snapshot(SnapshotState::Stale, None);
        assert_eq!(status_line(&s, ts(BASE)), "⚠ Stale");
    }

    #[test]
    fn status_line_stale_with_clock_skew_does_not_go_negative() {
        // A cache "written in the future" is a skewed clock, not time travel.
        let s = snapshot(SnapshotState::Stale, Some(BASE + 300));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "⚠ Claude Code CLI last reported 0 min ago"
        );
    }

    #[test]
    fn status_line_fresh_under_a_minute_is_just_now() {
        let s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "Updated by Claude Code CLI just now"
        );
    }

    #[test]
    fn status_line_fresh_one_minute_is_singular() {
        let s = snapshot(SnapshotState::Fresh, Some(BASE - 60));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "Updated by Claude Code CLI 1 min ago"
        );
    }

    #[test]
    fn status_line_fresh_minutes_ago() {
        let s = snapshot(SnapshotState::Fresh, Some(BASE - 185));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "Updated by Claude Code CLI 3 min ago"
        );
    }

    #[test]
    fn status_line_fresh_with_clock_skew_is_just_now() {
        let s = snapshot(SnapshotState::Fresh, Some(BASE + 30));
        assert_eq!(
            status_line(&s, ts(BASE)),
            "Updated by Claude Code CLI just now"
        );
    }

    #[test]
    fn tooltip_text_has_all_three_lines() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        s.session = Some(metric(Some(42.0), Some(BASE + 1000)));
        s.weekly = Some(metric(Some(61.0), Some(BASE + 1000)));
        assert_eq!(
            tooltip_text(&s, ts(BASE), false),
            "Session: 42% · resets in 16 min\nWeekly: 61% · resets in 16 min\nUpdated by Claude Code CLI just now"
        );
    }

    #[test]
    fn tooltip_without_a_session_limit_has_no_session_row() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE));
        s.weekly = Some(metric(Some(12.0), Some(BASE + 1000)));
        assert_eq!(
            tooltip_text(&s, ts(BASE), false),
            "Weekly: 12% · resets in 16 min\nUpdated by Claude Code CLI just now"
        );
    }

    #[test]
    fn tooltip_with_neither_window_still_says_no_data_for_both() {
        let s = snapshot(SnapshotState::Fresh, Some(BASE));
        assert_eq!(
            tooltip_text(&s, ts(BASE), false),
            "Session: no data\nWeekly: no data\nUpdated by Claude Code CLI just now"
        );
    }

    #[test]
    fn refresh_message_without_a_session_limit_only_names_weekly() {
        let before = snapshot(SnapshotState::Fresh, Some(BASE - 300));
        let mut after = snapshot(SnapshotState::Fresh, Some(BASE - 10));
        after.weekly = Some(metric(Some(12.0), Some(BASE + 1000)));
        assert_eq!(
            refresh_message(&before, &after, ts(BASE)),
            "Updated — Weekly 12%"
        );
    }

    /// Builds a snapshot with both metrics populated.
    fn full(state: SnapshotState, written_at: i64, session: f64, weekly: f64) -> UsageSnapshot {
        let mut s = snapshot(state, Some(written_at));
        s.session = Some(metric(Some(session), Some(BASE + 1000)));
        s.weekly = Some(metric(Some(weekly), Some(BASE + 1000)));
        s
    }

    #[test]
    fn refresh_message_reports_updated_when_written_at_moved() {
        let before = full(SnapshotState::Fresh, BASE - 300, 5.0, 27.0);
        let after = full(SnapshotState::Fresh, BASE - 10, 7.0, 28.0);
        assert_eq!(
            refresh_message(&before, &after, ts(BASE)),
            "Updated — Session 7%, Weekly 28%"
        );
    }

    #[test]
    fn refresh_message_reports_updated_even_when_percentages_are_unchanged() {
        // A new report with identical numbers is still new data.
        let before = full(SnapshotState::Fresh, BASE - 300, 7.0, 28.0);
        let after = full(SnapshotState::Fresh, BASE - 10, 7.0, 28.0);
        assert_eq!(
            refresh_message(&before, &after, ts(BASE)),
            "Updated — Session 7%, Weekly 28%"
        );
    }

    #[test]
    fn refresh_message_reports_a_new_scoped_reading_with_an_unchanged_hook() {
        let before = full(SnapshotState::Fresh, BASE - 10, 7.0, 28.0);
        let mut after = before.clone();
        after.scoped_fetched_at = Some(ts(BASE - 20));
        after.scoped.push(crate::appcache::ScopedMetric {
            name: "Fable".to_string(),
            metric: metric(Some(71.0), Some(BASE + 1000)),
        });
        assert!(refresh_message(&before, &after, ts(BASE)).starts_with("Updated — "));
    }

    #[test]
    fn refresh_message_reports_a_weekly_reading_behind_a_newer_session_hook() {
        let mut before = full(SnapshotState::Fresh, BASE - 10, 64.0, 0.0);
        before.weekly = None;
        let usage = crate::appcache::AppUsage {
            weekly: Some(metric(Some(47.0), Some(BASE + 1000))),
            fetched_at: Some(ts(BASE - 20)),
            ..Default::default()
        };
        let after = crate::source::merge_snapshot(before.clone(), Some(usage.clone()), ts(BASE));
        assert_eq!(
            refresh_message(&before, &after, ts(BASE)),
            "Updated — Session 64%, Weekly 47%"
        );
        let older = crate::source::merge_snapshot(
            before,
            Some(crate::appcache::AppUsage {
                fetched_at: Some(ts(BASE - 30)),
                ..usage
            }),
            ts(BASE),
        );
        assert_eq!(
            refresh_message(&older, &after, ts(BASE)),
            "Updated — Session 64%, Weekly 47%"
        );
        assert!(refresh_message(&after, &after, ts(BASE)).starts_with("No new data"));
    }

    #[test]
    fn refresh_message_without_percentages_uses_dashes() {
        let before = snapshot(SnapshotState::Fresh, Some(BASE - 300));
        let after = snapshot(SnapshotState::Fresh, Some(BASE - 10));
        assert_eq!(
            refresh_message(&before, &after, ts(BASE)),
            "Updated — Session —, Weekly —"
        );
    }

    #[test]
    fn refresh_message_reports_no_new_data_with_the_last_report_age() {
        let before = full(SnapshotState::Fresh, BASE - 3600, 7.0, 28.0);
        let after = before.clone();
        assert_eq!(
            refresh_message(&before, &after, ts(BASE)),
            "No new data — Claude Code last reported 1 h ago"
        );
    }

    #[test]
    fn refresh_message_no_new_data_applies_to_a_stale_cache_too() {
        let before = full(SnapshotState::Stale, BASE - 3600, 7.0, 28.0);
        let mut after = before.clone();
        after.state = SnapshotState::Stale;
        assert!(refresh_message(&before, &after, ts(BASE)).starts_with("No new data — "));
    }

    #[test]
    fn refresh_message_for_a_missing_cache_points_at_the_hook() {
        let before = snapshot(SnapshotState::Missing, None);
        let after = snapshot(SnapshotState::Missing, None);
        assert_eq!(
            refresh_message(&before, &after, ts(BASE)),
            "No data — install the statusline hook"
        );
    }

    #[test]
    fn refresh_message_missing_wins_even_if_written_at_changed() {
        // A cache that became unreadable must not be announced as an update.
        let before = full(SnapshotState::Fresh, BASE - 300, 7.0, 28.0);
        let after = snapshot(SnapshotState::Missing, None);
        assert_eq!(
            refresh_message(&before, &after, ts(BASE)),
            "No data — install the statusline hook"
        );
    }

    #[test]
    fn status_message_missing_points_at_the_hook() {
        let s = snapshot(SnapshotState::Missing, None);
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "No usage data — install the statusline hook."
        );
    }

    #[test]
    fn status_message_fresh_with_both_percents() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        s.session = Some(metric(Some(32.0), Some(BASE + 1000)));
        s.weekly = Some(metric(Some(33.0), Some(BASE + 12 * 3600)));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "You've used 32% of your 5-hour session (resets in 16 min) and 33% \
             of your weekly limit (resets in 12 h)."
        );
    }

    #[test]
    fn forecast_counts_down_from_each_windows_sample_time() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE + 9 * 60));
        s.session = Some(metric(Some(10.0), Some(BASE + 275 * 60)));
        s.session_fetched_at = Some(ts(BASE));
        s.weekly = Some(metric(Some(50.0), Some(BASE + 7 * 86400 - 55 * 60)));
        s.weekly_fetched_at = Some(ts(BASE + 5 * 60));
        assert_eq!(
            forecast_lines(&s, ts(BASE + 9 * 60), true),
            ["Session left: ~3h36m", "Weekly left: ~56m"]
        );
    }

    #[test]
    fn forecast_skips_elapsed_estimates_and_samples_before_the_window() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE));
        s.session_fetched_at = Some(ts(BASE));
        for reset_minutes in [295, 301] {
            s.session = Some(metric(Some(50.0), Some(BASE + reset_minutes * 60)));
            let now = ts(BASE + 5 * 60);
            assert_eq!(
                status_message(&s, now, &summary_prefs(true, false)),
                status_message(&s, now, &summary_prefs(false, false))
            );
        }
    }

    #[test]
    fn usage_forecast_tracks_each_window_independently() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE));
        s.weekly = Some(metric(Some(88.0), Some(BASE + 2 * 86400)));
        s.session = Some(metric(Some(56.0), Some(BASE + 3 * 3600)));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "You've used 56% of your 5-hour session (resets in 3 h) and 88% of your weekly limit (resets in 2 d)."
        );
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(true, false)),
            "You've used 56% of your 5-hour session (resets in 3 h) and 88% of your weekly limit (resets in 2 d). At this pace, you’ll reach your session limit in about 1 hour and 34 minutes and your weekly limit in about 16 hours and 21 minutes."
        );
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, true)),
            "Session: 56%, resets in 3h.\nWeekly: 88%, resets in 2d."
        );
        let concise = status_message(&s, ts(BASE), &summary_prefs(true, true));
        assert_eq!(
            concise,
            "Session: 56%, resets in 3h.\nWeekly: 88%, resets in 2d.\nSession left: ~1h34m.\nWeekly left: ~16h21m."
        );
        assert_eq!(
            concise.replace('\n', " "),
            "Session: 56%, resets in 3h. Weekly: 88%, resets in 2d. Session left: ~1h34m. Weekly left: ~16h21m."
        );
        s.session = Some(metric(Some(40.0), Some(BASE + 3 * 3600)));
        s.weekly_fetched_at = Some(ts(BASE - 3600));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(true, false)),
            "You've used 40% of your 5-hour session (resets in 3 h) and 88% of your weekly limit (resets in 2 d). At this pace, your session quota should last until reset."
        );
        s.state = SnapshotState::Stale;
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(true, false)),
            status_message(&s, ts(BASE), &summary_prefs(false, false))
        );
    }

    #[test]
    fn standard_forecast_leads_with_the_limit_at_risk() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE));
        s.weekly = Some(metric(Some(26.0), Some(BASE + 6 * 86400)));
        assert_eq!(
            forecast_sentence(&s, ts(BASE)).as_deref(),
            Some("At this pace, you’ll reach your weekly limit in about 2 days and 20 hours.")
        );
        s.session = Some(metric(Some(10.0), Some(BASE + 3 * 3600)));
        assert_eq!(
            forecast_sentence(&s, ts(BASE)).as_deref(),
            Some(
                "At this pace, you’ll reach your weekly limit in about 2 days and 20 hours, but your session quota should last until reset."
            )
        );
        s.weekly = Some(metric(Some(10.0), Some(BASE + 6 * 86400)));
        assert_eq!(
            forecast_sentence(&s, ts(BASE)).as_deref(),
            Some("At this pace, both quotas should last until reset.")
        );
        s.session = Some(metric(Some(99.0), Some(BASE + 4 * 3600)));
        assert_eq!(
            forecast_sentence(&s, ts(BASE)).as_deref(),
            Some(
                "At this pace, you’ll reach your session limit in under a minute, but your weekly quota should last until reset."
            )
        );
        s.session = None;
        assert_eq!(
            forecast_sentence(&s, ts(BASE)).as_deref(),
            Some("At this pace, your weekly quota should last until reset.")
        );
    }

    #[test]
    fn usage_forecast_skips_a_stale_session_across_cache_and_cli_merges() {
        use crate::appcache::AppUsage;
        use crate::source::merge_snapshot;

        let now = ts(BASE);
        let hook = snapshot(SnapshotState::Fresh, Some(BASE - 10));
        let cache = AppUsage {
            session: Some(metric(Some(60.0), Some(BASE + 3 * 3600))),
            fetched_at: Some(ts(BASE - 3600)),
            ..Default::default()
        };
        let local = merge_snapshot(hook, Some(cache), now);
        let report = AppUsage {
            fetched_at: Some(now),
            ..Default::default()
        };
        let merged = merge_snapshot(local, Some(report), now);
        assert_eq!(merged.state, SnapshotState::Fresh);
        assert!(merged.session.is_some());
        assert_eq!(
            status_message(&merged, now, &summary_prefs(true, true)),
            "Session: 60%, resets in 3h.\nWeekly: no data."
        );
    }

    #[test]
    fn usage_forecast_weekly_only_matches_the_demo() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE));
        s.weekly = Some(metric(Some(80.0), Some(BASE + 2 * 86400)));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(true, false)),
            "You've used 80% of your weekly limit (resets in 2 d). At this pace, you’ll reach your weekly limit in about 1 day and 6 hours."
        );
    }

    #[test]
    fn reached_limits_precede_any_remaining_forecast() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE));
        s.session = Some(metric(Some(100.0), Some(BASE + 3 * 3600)));
        s.weekly = Some(metric(Some(80.0), Some(BASE + 2 * 86400)));
        let standard = |s: &UsageSnapshot| status_message(s, ts(BASE), &summary_prefs(true, false));
        let concise = |s: &UsageSnapshot| status_message(s, ts(BASE), &summary_prefs(true, true));
        assert_eq!(
            standard(&s),
            "You've used 100% of your 5-hour session (resets in 3 h) and 80% of your weekly limit (resets in 2 d). You’ve reached your session limit. At this pace, you’ll reach your weekly limit in about 1 day and 6 hours."
        );
        assert_eq!(
            concise(&s),
            "Session: 100%, resets in 3h.\nWeekly: 80%, resets in 2d.\nSession limit reached.\nWeekly left: ~1d6h."
        );
        s.weekly = Some(metric(Some(100.0), Some(BASE + 2 * 86400)));
        assert_eq!(
            standard(&s),
            "You've used 100% of your 5-hour session (resets in 3 h) and 100% of your weekly limit (resets in 2 d). You’ve reached your session and weekly limits."
        );
        assert_eq!(
            concise(&s),
            "Session: 100%, resets in 3h.\nWeekly: 100%, resets in 2d.\nSession limit reached.\nWeekly limit reached."
        );
        s.session = None;
        assert_eq!(
            standard(&s),
            "You've used 100% of your weekly limit (resets in 2 d). You’ve reached your weekly limit."
        );
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "You've used 100% of your weekly limit (resets in 2 d)."
        );
        s.weekly = Some(metric(Some(101.0), Some(BASE + 2 * 86400)));
        assert_eq!(
            concise(&s),
            "Weekly: 101%, resets in 2d.\nWeekly limit reached."
        );
    }

    #[test]
    fn usage_forecast_requires_a_known_open_window_and_available_quota() {
        for (percent, reset) in [
            (None, Some(BASE + 3600)),
            (Some(40.0), None),
            (Some(40.0), Some(BASE)),
            (Some(40.0), Some(BASE + 5 * 3600)),
            (Some(40.0), Some(BASE + 6 * 3600)),
            (Some(99.5), Some(BASE + 3600)),
            (Some(100.0), Some(BASE)),
            (Some(f64::INFINITY), Some(BASE + 3600)),
            (Some(-1.0), Some(BASE + 3600)),
        ] {
            let mut s = snapshot(SnapshotState::Fresh, Some(BASE));
            s.session = Some(metric(percent, reset));
            let message = status_message(&s, ts(BASE), &summary_prefs(true, false));
            assert_eq!(
                message,
                status_message(&s, ts(BASE), &summary_prefs(false, false))
            );
        }
    }

    #[test]
    fn status_message_rounds_percents_like_the_menu_lines() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        s.session = Some(metric(Some(32.4), Some(BASE + 1000)));
        s.weekly = Some(metric(Some(32.5), Some(BASE + 1000)));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "You've used 32% of your 5-hour session (resets in 16 min) and 33% \
             of your weekly limit (resets in 16 min)."
        );
    }

    #[test]
    fn status_message_stale_appends_the_age() {
        let mut s = snapshot(SnapshotState::Stale, Some(BASE - 12 * 3600));
        s.session = Some(metric(Some(32.0), Some(BASE + 1000)));
        s.weekly = Some(metric(Some(33.0), Some(BASE + 12 * 3600)));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "You've used 32% of your 5-hour session (resets in 16 min) and 33% \
             of your weekly limit (resets in 12 h). Claude Code CLI last \
             reported 12 h ago."
        );
    }

    #[test]
    fn status_message_stale_without_a_written_at_omits_the_age_clause() {
        let mut s = snapshot(SnapshotState::Stale, None);
        s.session = Some(metric(Some(32.0), None));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "You've used 32% of your 5-hour session; weekly usage is unknown."
        );
    }

    #[test]
    fn status_message_weekly_missing_says_so() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        s.session = Some(metric(Some(32.0), Some(BASE + 1000)));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "You've used 32% of your 5-hour session (resets in 16 min); weekly \
             usage is unknown."
        );
    }

    #[test]
    fn status_message_without_a_session_limit_only_mentions_weekly() {
        // No `five_hour` window at all: the account has no 5-hour limit.
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        s.weekly = Some(metric(Some(33.0), Some(BASE + 12 * 3600)));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "You've used 33% of your weekly limit (resets in 12 h)."
        );
    }

    #[test]
    fn status_message_session_percent_absent_counts_as_unknown() {
        // A window present in the cache but with no percentage (an em dash in
        // the menu) is worded the same as no window at all.
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        s.session = Some(metric(None, Some(BASE + 1000)));
        s.weekly = Some(metric(Some(33.0), Some(BASE + 12 * 3600)));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "You've used 33% of your weekly limit (resets in 12 h); session \
             usage is unknown."
        );
    }

    #[test]
    fn status_message_no_metrics_at_all_but_not_missing() {
        // Valid JSON with no `rate_limits` at all (API-key billing): neither
        // window is known, but the hook is demonstrably installed and working.
        let s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "Claude hasn't reported any usage yet — open Claude Code and send a prompt to update."
        );
    }

    #[test]
    fn status_message_reset_without_a_resets_at_omits_the_parenthetical() {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE - 30));
        s.session = Some(metric(Some(32.0), None));
        s.weekly = Some(metric(Some(33.0), None));
        assert_eq!(
            status_message(&s, ts(BASE), &summary_prefs(false, false)),
            "You've used 32% of your 5-hour session and 33% of your weekly limit."
        );
    }

    #[test]
    fn settings_use_the_config_interval_when_the_env_is_unset() {
        let settings = Settings::new(
            Config {
                refresh_secs: 30,
                ..Config::default()
            },
            None,
        );
        assert!(!settings.env_locked);
        assert_eq!(settings.interval_handle().load(Ordering::Relaxed), 30);
    }

    #[test]
    fn settings_let_the_env_override_win_and_lock_the_interval() {
        let settings = Settings::new(
            Config {
                refresh_secs: 30,
                ..Config::default()
            },
            Some(2),
        );
        assert!(settings.env_locked);
        assert_eq!(settings.interval_handle().load(Ordering::Relaxed), 2);
    }

    #[test]
    fn snapshot_changed_detects_percent_and_state_changes() {
        let mut a = snapshot(SnapshotState::Fresh, Some(BASE));
        a.session = Some(metric(Some(42.0), Some(BASE + 100)));
        let mut b = a.clone();
        assert!(!snapshot_changed(&a, &b));

        b.session = Some(metric(Some(43.0), Some(BASE + 100)));
        assert!(snapshot_changed(&a, &b));

        let mut c = a.clone();
        c.state = SnapshotState::Stale;
        assert!(snapshot_changed(&a, &c));

        let mut d = a.clone();
        d.written_at = Some(ts(BASE + 5));
        assert!(snapshot_changed(&a, &d));

        let mut e = a.clone();
        e.weekly = Some(metric(Some(1.0), None));
        assert!(snapshot_changed(&a, &e));

        let mut session_refresh = e.clone();
        session_refresh.session_fetched_at = Some(ts(BASE - 5));
        assert!(snapshot_changed(&e, &session_refresh));

        let mut weekly_refresh = e.clone();
        weekly_refresh.weekly_fetched_at = Some(ts(BASE - 5));
        assert!(snapshot_changed(&e, &weekly_refresh));
    }

    /// All thresholds on, the shipped default.
    fn all_on() -> Notifier {
        Notifier::new(UsageWindow::Session, &NOTIFY_THRESHOLDS)
    }

    #[test]
    fn notifier_fires_once_per_enabled_threshold() {
        let mut n = all_on();
        assert_eq!(n.evaluate(Some(&metric(Some(10.0), Some(BASE)))), None);

        let alert = n
            .evaluate(Some(&metric(Some(51.0), Some(BASE))))
            .expect("crossing 50 fires");
        assert_eq!(alert.threshold, 50);
        assert!(!alert.critical);
        // Still above 50, below 75: no repeat.
        assert_eq!(n.evaluate(Some(&metric(Some(60.0), Some(BASE)))), None);

        let alert = n
            .evaluate(Some(&metric(Some(76.0), Some(BASE))))
            .expect("crossing 75 fires");
        assert_eq!(alert.threshold, 75);
        assert!(!alert.critical);
    }

    #[test]
    fn notifier_upper_thresholds_are_critical() {
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE))));
        for (percent, threshold) in [(91.0, 90), (99.0, 99), (100.0, 100)] {
            let alert = n
                .evaluate(Some(&metric(Some(percent), Some(BASE))))
                .unwrap_or_else(|| panic!("crossing {threshold} fires"));
            assert_eq!(alert.threshold, threshold);
            assert!(alert.critical, "{threshold} must be critical");
        }
    }

    #[test]
    fn notifier_fires_at_exactly_the_threshold() {
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE)))); // baseline
        let alert = n
            .evaluate(Some(&metric(Some(50.0), Some(BASE))))
            .expect("50.0 counts as reaching 50");
        assert_eq!(alert.threshold, 50);
    }

    #[test]
    fn notifier_jumping_past_several_thresholds_fires_only_the_highest() {
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE))));
        let alert = n
            .evaluate(Some(&metric(Some(99.5), Some(BASE))))
            .expect("fires");
        assert_eq!(alert.threshold, 99);
        // The ones it flew past must stay quiet while usage stays up there.
        assert_eq!(n.evaluate(Some(&metric(Some(99.6), Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(91.0), Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(80.0), Some(BASE)))), None);
    }

    #[test]
    fn notifier_does_not_refire_when_percent_wobbles_across_a_threshold() {
        // The hook cache and the app cache round the same window differently
        // and the merge flips between them as each refreshes, so at the
        // limit the notifier sees 100 -> 99 -> 100. One alert, not one per flip.
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE))));
        assert!(n.evaluate(Some(&metric(Some(100.0), Some(BASE)))).is_some());
        assert_eq!(n.evaluate(Some(&metric(Some(99.0), Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(100.0), Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(99.0), Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(100.0), Some(BASE)))), None);
    }

    #[test]
    fn notifier_does_not_rearm_on_a_drop_within_the_same_window() {
        // Usage never really falls inside a 5-hour window; a lower reading
        // is another source's rounding, not a fresh crossing.
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE))));
        assert!(n.evaluate(Some(&metric(Some(76.0), Some(BASE)))).is_some());
        assert_eq!(n.evaluate(Some(&metric(Some(60.0), Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(77.0), Some(BASE)))), None);
        // The next threshold up is still a real crossing.
        let alert = n
            .evaluate(Some(&metric(Some(90.0), Some(BASE))))
            .expect("90 crossed for the first time");
        assert_eq!(alert.threshold, 90);
    }

    #[test]
    fn notifier_rearms_when_window_resets_at_changes() {
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE))));
        assert!(n.evaluate(Some(&metric(Some(76.0), Some(BASE)))).is_some());
        // New window, still high -> fires again.
        let alert = n
            .evaluate(Some(&metric(Some(76.0), Some(BASE + 18_000))))
            .expect("new window re-arms");
        assert_eq!(alert.threshold, 75);
    }

    #[test]
    fn notifier_treats_small_resets_at_drift_as_the_same_window() {
        // The live bug: a source whose reset time crept forward a few seconds
        // per poll re-fired the same alert every tick.
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE)))); // baseline
        assert!(n.evaluate(Some(&metric(Some(82.0), Some(BASE)))).is_some());
        for tick in 1..=12 {
            assert_eq!(
                n.evaluate(Some(&metric(Some(82.0), Some(BASE + tick * 5)))),
                None,
                "re-fired after {}s of drift",
                tick * 5
            );
        }
    }

    #[test]
    fn notifier_window_tolerance_is_exactly_sixty_seconds() {
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE)))); // baseline
        assert!(n.evaluate(Some(&metric(Some(82.0), Some(BASE)))).is_some());
        // Sixty seconds either way is still the same window.
        assert_eq!(n.evaluate(Some(&metric(Some(82.0), Some(BASE + 60)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(82.0), Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(82.0), Some(BASE - 60)))), None);
        // A second more is a different window.
        let alert = n
            .evaluate(Some(&metric(Some(82.0), Some(BASE + 61))))
            .expect("past the tolerance, this is a rollover");
        assert_eq!(alert.threshold, 75);
    }

    #[test]
    fn notifier_ignores_a_reading_without_a_reset_time_for_window_tracking() {
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE)))); // baseline
        assert!(n.evaluate(Some(&metric(Some(82.0), Some(BASE)))).is_some());
        // Losing and regaining the reset time is not a rollover.
        assert_eq!(n.evaluate(Some(&metric(Some(82.0), None))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(82.0), None))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(82.0), Some(BASE)))), None);
        // A genuinely new window seen after the gap still re-arms.
        assert!(
            n.evaluate(Some(&metric(Some(82.0), Some(BASE + 18_000))))
                .is_some()
        );
    }

    #[test]
    fn notifier_without_any_reset_time_never_rearms() {
        // A source that never reports `resets_at` cannot tell windows apart,
        // so each threshold fires once for the life of the process rather
        // than on every wobble.
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), None)));
        assert!(n.evaluate(Some(&metric(Some(82.0), None))).is_some());
        assert_eq!(n.evaluate(Some(&metric(Some(70.0), None))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(82.0), None))), None);
    }

    #[test]
    fn notifier_baselines_on_the_first_reading_instead_of_firing() {
        // Restarting the tray at 82% must not re-announce the 75% crossing
        // that happened before it started.
        let mut n = all_on();
        assert_eq!(n.evaluate(Some(&metric(Some(82.0), Some(BASE)))), None);
        // Nor on any later reading that stays inside the same band.
        assert_eq!(n.evaluate(Some(&metric(Some(82.0), Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(89.9), Some(BASE)))), None);

        // A crossing the tray actually witnesses still fires, and only the
        // one that was crossed.
        let alert = n
            .evaluate(Some(&metric(Some(91.0), Some(BASE))))
            .expect("90 was crossed while watching");
        assert_eq!(alert.threshold, 90);
    }

    #[test]
    fn notifier_baseline_stays_quiet_through_a_dip_and_re_rise() {
        let mut n = all_on();
        assert_eq!(n.evaluate(Some(&metric(Some(82.0), Some(BASE)))), None);
        // A dip below 75 and back is source disagreement, not a crossing.
        assert_eq!(n.evaluate(Some(&metric(Some(70.0), Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(76.0), Some(BASE)))), None);
    }

    #[test]
    fn notifier_baselines_off_the_first_real_percentage_not_off_the_absence() {
        // A tray started before Claude Code has ever reported: the readings
        // without a percentage must not consume the baseline, or the first
        // real one (already at 82%) would fire.
        let mut n = all_on();
        assert_eq!(n.evaluate(None), None);
        assert_eq!(n.evaluate(Some(&metric(None, None))), None);
        assert_eq!(n.evaluate(Some(&metric(None, Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(82.0), Some(BASE)))), None);
        // ...and from there it behaves normally.
        let alert = n
            .evaluate(Some(&metric(Some(99.0), Some(BASE))))
            .expect("a witnessed crossing");
        assert_eq!(alert.threshold, 99);
    }

    #[test]
    fn notifier_ignores_missing_data_without_rearming() {
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE)))); // baseline
        assert!(n.evaluate(Some(&metric(Some(76.0), Some(BASE)))).is_some());
        assert_eq!(n.evaluate(None), None);
        assert_eq!(n.evaluate(Some(&metric(None, Some(BASE)))), None);
        // Data comes back unchanged: must not re-fire.
        assert_eq!(n.evaluate(Some(&metric(Some(76.0), Some(BASE)))), None);
    }

    #[test]
    fn notifier_with_no_thresholds_never_fires() {
        let mut n = Notifier::new(UsageWindow::Session, &[]);
        assert_eq!(n.evaluate(Some(&metric(Some(100.0), Some(BASE)))), None);
    }

    #[test]
    fn notifier_skips_disabled_thresholds_and_fires_the_next_enabled_one() {
        // Only 50 and 100 on: passing 76 must stay silent, 100 must not.
        let mut n = Notifier::new(UsageWindow::Session, &[50, 100]);
        n.evaluate(Some(&metric(Some(10.0), Some(BASE)))); // baseline
        let alert = n
            .evaluate(Some(&metric(Some(51.0), Some(BASE))))
            .expect("50 is on");
        assert_eq!(alert.threshold, 50);
        assert_eq!(n.evaluate(Some(&metric(Some(91.0), Some(BASE)))), None);
        let alert = n
            .evaluate(Some(&metric(Some(100.0), Some(BASE))))
            .expect("100 is on");
        assert_eq!(alert.threshold, 100);
    }

    #[test]
    fn notifier_reenabling_a_threshold_already_passed_does_not_fire() {
        // The reconfigure edge: 90 is off while usage climbs past it, then the
        // user switches it back on. Nothing happened at 90 that the user asked
        // to hear about, so it must stay silent until a real crossing.
        let mut n = Notifier::new(UsageWindow::Session, &[50, 75]);
        n.evaluate(Some(&metric(Some(10.0), Some(BASE))));
        assert!(n.evaluate(Some(&metric(Some(95.0), Some(BASE)))).is_some());

        n.set_enabled(&NOTIFY_THRESHOLDS);
        assert_eq!(n.evaluate(Some(&metric(Some(95.0), Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(96.0), Some(BASE)))), None);

        // A genuine later crossing of 99 still fires.
        let alert = n
            .evaluate(Some(&metric(Some(99.0), Some(BASE))))
            .expect("99 is a fresh crossing");
        assert_eq!(alert.threshold, 99);
    }

    #[test]
    fn notifier_reenabling_stays_quiet_until_the_next_window() {
        let mut n = Notifier::new(UsageWindow::Session, &[50, 75]);
        // The startup baseline, which is silent whatever it reads.
        assert_eq!(n.evaluate(Some(&metric(Some(95.0), Some(BASE)))), None);
        n.set_enabled(&NOTIFY_THRESHOLDS);
        // A dip and re-rise inside the same window is still not a crossing.
        assert_eq!(n.evaluate(Some(&metric(Some(80.0), Some(BASE)))), None);
        assert_eq!(n.evaluate(Some(&metric(Some(92.0), Some(BASE)))), None);
        // The next window is.
        let alert = n
            .evaluate(Some(&metric(Some(92.0), Some(BASE + 18_000))))
            .expect("new window");
        assert_eq!(alert.threshold, 90);
    }

    #[test]
    fn notifier_disabling_a_threshold_silences_it_immediately() {
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE))));
        n.set_enabled(&[100]);
        assert_eq!(n.evaluate(Some(&metric(Some(99.0), Some(BASE)))), None);
    }

    #[test]
    fn alert_text_differs_by_urgency() {
        let warn = UsageAlert {
            window: UsageWindow::Session,
            threshold: 50,
            percent: 51.0,
            resets_at: None,
            critical: false,
            profile: None,
        };
        assert_eq!(warn.summary(), "Claude session usage 51%");
        assert!(warn.body(ts(0)).contains("50%"));

        let crit = UsageAlert {
            window: UsageWindow::Session,
            threshold: 90,
            percent: 91.0,
            resets_at: None,
            critical: true,
            profile: None,
        };
        assert_eq!(crit.summary(), "Claude session usage 91%");
        assert!(crit.body(ts(0)).contains("90%"));

        // 100% is not "close to the limit" — it is the limit.
        let full = UsageAlert {
            window: UsageWindow::Session,
            threshold: 100,
            percent: 100.0,
            resets_at: None,
            critical: true,
            profile: None,
        };
        assert_eq!(full.summary(), "Claude session usage 100%");
        assert!(full.body(ts(0)).contains("fully used"));
    }

    #[test]
    fn alert_body_says_when_the_window_resets() {
        let crit = UsageAlert {
            window: UsageWindow::Session,
            threshold: 90,
            percent: 91.0,
            critical: true,
            resets_at: Some(ts(BASE)),
            profile: None,
        };
        assert_eq!(
            crit.body(ts(BASE - 2 * 3600)),
            "The 5-hour window is above 90%. You are close to the limit. It resets in 2 h."
        );

        let full = UsageAlert {
            window: UsageWindow::Session,
            threshold: 100,
            percent: 100.0,
            critical: true,
            resets_at: Some(ts(BASE)),
            profile: None,
        };
        assert_eq!(
            full.body(ts(BASE - 45 * 60)),
            "The 5-hour window is fully used. Further requests will wait for the reset in 45 min."
        );

        // A reset that has already passed says nothing rather than lying.
        assert_eq!(
            crit.body(ts(BASE + 60)),
            "The 5-hour window is above 90%. You are close to the limit."
        );
    }

    #[test]
    fn evaluate_carries_the_reset_time_into_the_alert() {
        let mut n = all_on();
        n.evaluate(Some(&metric(Some(10.0), Some(BASE))));
        let alert = n
            .evaluate(Some(&metric(Some(55.0), Some(BASE))))
            .expect("50 crossed");
        assert_eq!(alert.resets_at, Some(ts(BASE)));
    }

    #[test]
    fn alerts_name_their_profile_when_they_have_one() {
        let alert = UsageAlert {
            window: UsageWindow::Session,
            threshold: 75,
            percent: 76.0,
            resets_at: None,
            critical: false,
            profile: Some("work".into()),
        };
        assert_eq!(alert.summary(), "Claude session usage 76% (work)");
        let reset = ResetAlert {
            window: UsageWindow::Weekly,
            at: ts(0),
            profile: Some("work".into()),
        };
        assert_eq!(reset.body(), "work: Weekly quota reset — fresh week");
    }

    #[test]
    fn reset_notifier_fires_once_when_the_window_it_watched_comes_due() {
        let mut r = ResetNotifier::default();
        let at = ts(BASE + 600);
        assert_eq!(r.evaluate(Some(at), ts(BASE), true), None);
        assert_eq!(r.deadline(), Some(at));

        let fired = r
            .evaluate(Some(at), ts(BASE + 600), true)
            .expect("due at exactly resets_at");
        assert_eq!(fired, at);
        assert_eq!(r.deadline(), None);

        // The cache still reports the same (now past) resets_at for as long as
        // Claude Code stays idle: never fire twice for it.
        assert_eq!(r.evaluate(Some(at), ts(BASE + 900), true), None);
        assert_eq!(r.evaluate(Some(at), ts(BASE + 20_000), true), None);
    }

    #[test]
    fn reset_notifier_fires_again_for_the_next_window() {
        let mut r = ResetNotifier::default();
        let first = ts(BASE + 600);
        r.evaluate(Some(first), ts(BASE), true);
        assert!(r.evaluate(Some(first), ts(BASE + 600), true).is_some());

        let second = ts(BASE + 18_600);
        assert_eq!(r.evaluate(Some(second), ts(BASE + 700), true), None);
        let fired = r
            .evaluate(Some(second), ts(BASE + 18_600), true)
            .expect("the next window fires too");
        assert_eq!(fired, second);
    }

    #[test]
    fn reset_notifier_stays_silent_without_a_resets_at() {
        let mut r = ResetNotifier::default();
        assert_eq!(r.evaluate(None, ts(BASE), true), None);
        assert_eq!(r.evaluate(None, ts(BASE + 100_000), true), None);
        assert_eq!(r.deadline(), None);
    }

    #[test]
    fn reset_notifier_ignores_a_window_that_expired_before_the_tray_saw_it() {
        // Startup against a stale cache: announcing a reset that happened
        // hours ago would be noise.
        let mut r = ResetNotifier::default();
        assert_eq!(r.evaluate(Some(ts(BASE - 3600)), ts(BASE), true), None);
        assert_eq!(r.deadline(), None);
    }

    #[test]
    fn reset_notifier_consumes_the_crossing_while_disabled() {
        let mut r = ResetNotifier::default();
        let at = ts(BASE + 600);
        r.evaluate(Some(at), ts(BASE), false);
        assert_eq!(r.evaluate(Some(at), ts(BASE + 600), false), None);
        // Switching the setting back on must not resurrect the old crossing.
        assert_eq!(r.evaluate(Some(at), ts(BASE + 601), true), None);
    }

    #[test]
    fn reset_notifier_still_fires_if_the_cache_disappears_mid_window() {
        // Claude Code idle plus a deleted cache file: the reset is still a
        // fact about the clock, and the pending deadline must be consumed
        // either way — a deadline that stayed due would spin the poll loop.
        let mut r = ResetNotifier::default();
        let at = ts(BASE + 600);
        r.evaluate(Some(at), ts(BASE), true);
        let fired = r
            .evaluate(None, ts(BASE + 600), true)
            .expect("fires from the clock alone");
        assert_eq!(fired, at);
        assert_eq!(r.deadline(), None);
        assert_eq!(r.evaluate(None, ts(BASE + 601), true), None);
        assert_eq!(r.deadline(), None);
    }

    #[test]
    fn reset_notifier_consumes_the_deadline_even_when_disabled() {
        let mut r = ResetNotifier::default();
        let at = ts(BASE + 600);
        r.evaluate(Some(at), ts(BASE), false);
        assert_eq!(r.evaluate(None, ts(BASE + 600), false), None);
        assert_eq!(r.deadline(), None);
    }

    #[test]
    fn reset_alert_bodies_name_their_window() {
        let at = ts(BASE);
        let body = |window| {
            ResetAlert {
                window,
                at,
                profile: None,
            }
            .body()
        };
        assert_eq!(
            body(UsageWindow::Session),
            "Session quota reset — fresh 5-hour window"
        );
        assert_eq!(body(UsageWindow::Weekly), "Weekly quota reset — fresh week");
        assert_eq!(
            body(UsageWindow::Scoped("Fable".to_string())),
            "Fable weekly quota reset — fresh week"
        );
    }

    /// A snapshot with all three window kinds armed at distinct deadlines.
    fn all_windows_snapshot() -> UsageSnapshot {
        let mut s = snapshot(SnapshotState::Fresh, Some(BASE));
        s.session = Some(metric(Some(42.0), Some(BASE + 600)));
        s.weekly = Some(metric(Some(61.0), Some(BASE + 1200)));
        s.scoped = vec![fable(71.0, Some(BASE + 1800))];
        s
    }

    #[test]
    fn reset_notifiers_deadline_is_the_earliest_pending_window() {
        let mut r = ResetNotifiers::new();
        assert!(
            r.evaluate(&all_windows_snapshot(), ts(BASE), true)
                .is_empty()
        );
        assert_eq!(r.deadline(), Some(ts(BASE + 600)));
    }

    #[test]
    fn reset_notifiers_fire_each_window_with_its_own_label() {
        let mut r = ResetNotifiers::new();
        let s = all_windows_snapshot();
        r.evaluate(&s, ts(BASE), true);

        let alerts = r.evaluate(&s, ts(BASE + 600), true);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].window, UsageWindow::Session);
        assert_eq!(alerts[0].at, ts(BASE + 600));
        assert_eq!(r.deadline(), Some(ts(BASE + 1200)));

        // Both remaining windows come due while the loop was asleep: one
        // alert each, in the same pass.
        let alerts = r.evaluate(&s, ts(BASE + 1800), true);
        let windows: Vec<&UsageWindow> = alerts.iter().map(|alert| &alert.window).collect();
        assert!(windows.contains(&&UsageWindow::Weekly), "{windows:?}");
        assert!(
            windows.contains(&&UsageWindow::Scoped("Fable".to_string())),
            "{windows:?}"
        );
        assert_eq!(r.deadline(), None);
    }

    #[test]
    fn reset_notifiers_still_fire_a_bucket_that_vanished_from_the_cache() {
        // The app cache can stop mentioning a model bucket (a fresh blob with
        // fewer rows); its reset is still a fact about the clock.
        let mut r = ResetNotifiers::new();
        r.evaluate(&all_windows_snapshot(), ts(BASE), true);

        let mut without_fable = all_windows_snapshot();
        without_fable.scoped.clear();
        let alerts = r.evaluate(&without_fable, ts(BASE + 1800), true);
        assert!(
            alerts
                .iter()
                .any(|alert| alert.window == UsageWindow::Scoped("Fable".to_string())),
            "{alerts:?}"
        );
        assert_eq!(r.deadline(), None);
    }

    #[test]
    fn tooltip_countdown_moves_with_the_clock_alone() {
        // The substrate of the poll loop's ticker: with the data frozen, the
        // rendered text still changes as `now` advances, which is what the
        // loop's rendered-text comparison keys off.
        let s = all_windows_snapshot();
        let early = tooltip_text(&s, ts(BASE), false);
        assert!(early.contains("resets in 10 min"), "{early}");
        let later = tooltip_text(&s, ts(BASE + 300), false);
        assert!(later.contains("resets in 5 min"), "{later}");
        assert_ne!(early, later);
    }

    #[test]
    fn poll_wait_is_the_interval_when_nothing_is_pending() {
        assert_eq!(poll_wait(60, None, ts(BASE)), Duration::from_secs(60));
    }

    #[test]
    fn poll_wait_is_clamped_to_a_nearer_reset() {
        assert_eq!(
            poll_wait(60, Some(ts(BASE + 10)), ts(BASE)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn poll_wait_keeps_the_interval_when_the_reset_is_further_out() {
        assert_eq!(
            poll_wait(5, Some(ts(BASE + 4000)), ts(BASE)),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn poll_wait_for_a_due_or_past_reset_is_zero() {
        assert_eq!(poll_wait(60, Some(ts(BASE)), ts(BASE)), Duration::ZERO);
        assert_eq!(poll_wait(60, Some(ts(BASE - 90)), ts(BASE)), Duration::ZERO);
    }

    /// Walks the poll loop's own sequence — evaluate, then wait for
    /// `poll_wait` — over a simulated hour with a 60 s interval, checking that
    /// the reset lands on time and that the loop never sits in a zero-wait
    /// spin.
    #[test]
    fn simulated_poll_loop_fires_the_reset_on_time_without_spinning() {
        let mut r = ResetNotifier::default();
        let reset_at = BASE + 1_000;
        let mut now = BASE;
        let mut fired_at: Option<i64> = None;
        let mut zero_waits = 0;

        for _ in 0..200 {
            if now > BASE + 3_600 {
                break;
            }
            if let Some(fired) = r.evaluate(Some(ts(reset_at)), ts(now), true) {
                assert_eq!(fired, ts(reset_at));
                assert!(fired_at.is_none(), "fired twice");
                fired_at = Some(now);
            }
            let wait = poll_wait(60, r.deadline(), ts(now));
            if wait.is_zero() {
                zero_waits += 1;
            }
            // A zero wait is only legitimate as the single cycle that
            // consumes a due deadline.
            assert!(zero_waits <= 1, "poll loop spun at {now}");
            now += i64::try_from(wait.as_secs()).unwrap_or(i64::MAX);
            if wait.is_zero() {
                // The real loop still does a cache read on this pass; time
                // moves on regardless.
                now += 1;
            }
        }

        assert_eq!(fired_at, Some(reset_at), "reset fired late or not at all");
    }

    #[test]
    fn pinned_styles_are_named_for_the_ui_not_for_the_icon() {
        // "mono-dark" = my UI is dark = light icon, and vice versa. The portal
        // value is irrelevant for both, whichever way it points.
        for portal_dark in [true, false] {
            assert_eq!(
                resolve_appearance(IconStyle::MonoDark, portal_dark),
                IconAppearance::Mono { dark_ui: true }
            );
            assert_eq!(
                resolve_appearance(IconStyle::MonoLight, portal_dark),
                IconAppearance::Mono { dark_ui: false }
            );
            assert_eq!(
                resolve_appearance(IconStyle::Color, portal_dark),
                IconAppearance::Color
            );
        }
    }

    #[test]
    fn auto_follows_the_portal() {
        assert_eq!(
            resolve_appearance(IconStyle::MonoAuto, true),
            IconAppearance::Mono { dark_ui: true }
        );
        assert_eq!(
            resolve_appearance(IconStyle::MonoAuto, false),
            IconAppearance::Mono { dark_ui: false }
        );
    }

    #[test]
    fn the_appearance_handle_defaults_to_a_dark_ui_until_the_portal_speaks() {
        let handle = AppearanceHandle::new(IconStyle::MonoAuto);
        assert_eq!(handle.resolved(), IconAppearance::Mono { dark_ui: true });
    }

    #[test]
    fn appearance_changes_report_whether_a_repaint_is_needed() {
        let handle = AppearanceHandle::new(IconStyle::Color);
        assert!(!handle.set_style(IconStyle::Color), "no-op selection");
        assert!(handle.set_style(IconStyle::MonoAuto));
        assert_eq!(handle.resolved(), IconAppearance::Mono { dark_ui: true });

        // Under auto, a portal change repaints.
        assert!(handle.set_portal_dark(false));
        assert_eq!(handle.resolved(), IconAppearance::Mono { dark_ui: false });
        assert!(!handle.set_portal_dark(false), "same value again");

        // Two styles that resolve identically need no repaint: auto currently
        // says "light UI", which is exactly what mono-light pins.
        assert!(!handle.set_style(IconStyle::MonoLight));
        // ...and once pinned, the portal no longer moves the icon.
        assert!(!handle.set_portal_dark(true));
        assert_eq!(handle.resolved(), IconAppearance::Mono { dark_ui: false });
    }

    #[test]
    fn the_tray_renders_with_the_configured_style() {
        let settings = Settings::new(
            Config {
                icon_style: IconStyle::MonoLight,
                ..Config::default()
            },
            None,
        );
        assert_eq!(
            settings.appearance_handle().resolved(),
            IconAppearance::Mono { dark_ui: false }
        );
    }

    /// The macOS backend asks the core which appearance it is about to render
    /// in, and turns the answer into "is this an AppKit template image". If
    /// this ever stopped tracking the setting, the menu bar icon would either
    /// lose its colors or stop following the system theme.
    #[test]
    fn the_core_reports_the_appearance_it_renders_with() {
        for (style, expected) in [
            (IconStyle::Color, IconAppearance::Color),
            (IconStyle::MonoDark, IconAppearance::Mono { dark_ui: true }),
            (
                IconStyle::MonoLight,
                IconAppearance::Mono { dark_ui: false },
            ),
        ] {
            let (core, _rx) = core_for(
                timeless(SnapshotState::Fresh),
                Config {
                    icon_style: style,
                    ..Config::default()
                },
                None,
            );
            assert_eq!(core.appearance(), expected, "{style:?}");
        }
    }

    #[test]
    fn no_update_is_known_until_the_checker_reports_one() {
        // The menu row's presence is exactly "is there something in the slot",
        // so that is what this pins.
        let settings = Settings::new(Config::default(), None);
        let handle = settings.update_handle();
        assert_eq!(handle.get(), None);

        let found = Update {
            version: "0.2.0".into(),
            url: "https://example.test/releases/tag/v0.2.0".into(),
        };
        handle.set(Some(found.clone()));
        assert_eq!(settings.update.get(), Some(found.clone()));
        assert_eq!(found.label(), "⬆ Update available: v0.2.0");

        // A later check that finds nothing clears the row again.
        handle.set(None);
        assert_eq!(settings.update.get(), None);
    }

    #[test]
    fn the_cli_refresh_flag_starts_from_the_config() {
        for enabled in [true, false] {
            let settings = Settings::new(
                Config {
                    cli_refresh: enabled,
                    ..Config::default()
                },
                None,
            );
            assert_eq!(
                settings.cli_refresh_handle().load(Ordering::Relaxed),
                enabled
            );
        }
    }

    #[test]
    fn the_cli_refresh_row_reflects_the_config() {
        let (core, _rx) = core_for(
            timeless(SnapshotState::Fresh),
            Config {
                cli_refresh: false,
                ..Config::default()
            },
            None,
        );
        let menu = core.menu_with(ts(BASE), all_available());
        let settings = submenu(&menu, "Settings");
        let row = settings
            .iter()
            .find_map(|row| match row {
                MenuRow::Check {
                    label,
                    checked,
                    action,
                    ..
                } if label == "Refresh usage via Claude CLI" => Some((*checked, action.clone())),
                _ => None,
            })
            .expect("the CLI refresh checkbox exists");
        assert_eq!(row, (false, MenuAction::ToggleCliRefresh));
    }

    #[test]
    fn usage_forecast_checkbox_and_status_request_follow_config() {
        for (show_forecast, concise) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let config = Config {
                concise_notifications: concise,
                show_usage_forecast: show_forecast,
                ..Config::default()
            };
            let mut reading = snapshot(SnapshotState::Fresh, Some(BASE));
            reading.weekly = Some(metric(Some(80.0), Some(BASE + 2 * 86400)));
            let (mut core, rx) = core_for(reading.clone(), config, None);
            let menu = core.menu_with(ts(BASE), all_available());
            let tooltip = tooltip_text(&reading, ts(BASE), show_forecast);
            let rows = labels(&menu);
            assert_eq!(rows[0], "Weekly: 80% · resets in 2 d");
            assert_eq!(
                rows[1] == "Weekly quota may run out in ~1 d 6 h",
                show_forecast
            );
            assert_eq!(
                tooltip,
                rows[..if show_forecast { 3 } else { 2 }].join("\n")
            );
            assert!(submenu(&menu, "Settings").contains(&MenuRow::Check {
                label: "Show usage forecast".into(),
                action: MenuAction::ToggleUsageForecast,
                checked: show_forecast,
                enabled: true,
            }));
            assert!(submenu(&menu, "Settings").contains(&MenuRow::Check {
                label: "Use concise notifications".into(),
                action: MenuAction::ToggleConciseNotifications,
                checked: concise,
                enabled: true,
            }));
            assert_eq!(
                core.settings.notify_handle().get().concise_notifications,
                concise
            );
            assert_eq!(
                menu.contains(&MenuRow::action(
                    "Show usage summary",
                    MenuAction::ShowStatus
                )),
                cfg!(target_os = "macos") && (show_forecast || concise)
            );
            core.activate(&MenuAction::ShowStatus);
            assert_eq!(rx.try_recv(), Ok(Wake::ShowStatus));
            assert_eq!(
                core.settings.notify_handle().get().show_usage_forecast,
                show_forecast
            );
        }
    }

    #[test]
    fn the_update_check_flag_starts_from_the_config() {
        for enabled in [true, false] {
            let settings = Settings::new(
                Config {
                    check_updates: enabled,
                    ..Config::default()
                },
                None,
            );
            assert_eq!(
                settings.check_updates_handle().load(Ordering::Relaxed),
                enabled
            );
        }
    }

    #[test]
    fn notify_prefs_are_shared_live_between_the_menu_and_the_poll_loop() {
        let settings = Settings::new(Config::default(), None);
        let handle = settings.notify_handle();
        assert_eq!(
            handle.get(),
            NotifyPrefs {
                thresholds: NOTIFY_THRESHOLDS.to_vec(),
                on_reset: true,
                weekly: true,
                models: true,
                show_usage_forecast: false,
                concise_notifications: false,
            }
        );

        let changed = NotifyPrefs {
            thresholds: vec![100],
            on_reset: false,
            weekly: false,
            models: true,
            show_usage_forecast: true,
            concise_notifications: true,
        };
        settings.notify.set(changed.clone());
        assert_eq!(handle.get(), changed);
    }

    // ---- the menu model -------------------------------------------------
    //
    // The rows are what the user actually sees, and every backend renders
    // them verbatim, so these pin the model rather than any one platform's
    // menu API.

    /// A core with a channel kept alive (dropping the receiver would make
    /// every `send` a silent no-op, which these tests do not exercise).
    fn core_for(
        snapshot: UsageSnapshot,
        config: Config,
        env_secs: Option<u64>,
    ) -> (TrayCore, std::sync::mpsc::Receiver<Wake>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            TrayCore::new(snapshot, Settings::new(config, env_secs), tx),
            rx,
        )
    }

    /// Everything available: the state a healthy desktop reports.
    fn all_available() -> MenuEnv {
        MenuEnv {
            can_persist: true,
            autostart_available: true,
            autostart_enabled: false,
        }
    }

    /// One row, flattened to something a test can assert on. Separators and
    /// radio groups have no label of their own.
    fn label_of(row: &MenuRow) -> String {
        match row {
            MenuRow::Info { label }
            | MenuRow::Action { label, .. }
            | MenuRow::Check { label, .. }
            | MenuRow::SubMenu { label, .. } => label.clone(),
            MenuRow::Radio { .. } => "<radio>".to_string(),
            MenuRow::Separator => "---".to_string(),
        }
    }

    fn labels(rows: &[MenuRow]) -> Vec<String> {
        rows.iter().map(label_of).collect()
    }

    fn submenu<'a>(rows: &'a [MenuRow], label: &str) -> &'a [MenuRow] {
        rows.iter()
            .find_map(|row| match row {
                MenuRow::SubMenu { label: l, rows } if l == label => Some(rows.as_slice()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {label:?} submenu"))
    }

    /// A snapshot with percentages but no reset times, so the labels do not
    /// depend on the machine's time zone.
    fn timeless(state: SnapshotState) -> UsageSnapshot {
        UsageSnapshot {
            session: Some(metric(Some(42.0), None)),
            weekly: Some(metric(Some(61.0), None)),
            written_at: Some(ts(BASE - 60)),
            state,
            ..UsageSnapshot::default()
        }
    }

    /// Two profiles, `default` at 42% and `work` at 80%, as the reader would
    /// combine them with the icon following `default`.
    fn two_profiles() -> UsageSnapshot {
        let mut work = timeless(SnapshotState::Fresh);
        work.session = Some(metric(Some(80.0), None));
        let mut top = timeless(SnapshotState::Fresh);
        top.profiles = vec![
            ProfileUsage {
                name: "default".into(),
                snapshot: timeless(SnapshotState::Fresh),
                on_icon: true,
            },
            ProfileUsage {
                name: "work".into(),
                snapshot: work,
                on_icon: false,
            },
        ];
        top
    }

    #[test]
    fn with_two_profiles_the_menu_shows_a_section_for_each() {
        let (core, _rx) = core_for(two_profiles(), Config::default(), None);
        let rows = core.menu_with(ts(BASE), all_available());
        assert_eq!(
            &labels(&rows)[..9],
            &[
                "● Profile: default",
                "Session: 42%",
                "Weekly: 61%",
                "Updated by Claude Code CLI 1 min ago",
                "---",
                "○ Profile: work",
                "Session: 80%",
                "Weekly: 61%",
                "Updated by Claude Code CLI 1 min ago",
            ]
        );
    }

    #[test]
    fn moving_the_icon_to_another_profile_counts_as_a_change() {
        let before = two_profiles();
        let mut after = two_profiles();
        after.profiles[0].on_icon = false;
        after.profiles[1].on_icon = true;
        assert!(snapshot_changed(&before, &after));
    }

    #[test]
    fn icon_follows_is_offered_only_with_more_than_one_profile() {
        let (single, _rx) = core_for(timeless(SnapshotState::Fresh), Config::default(), None);
        let rows = single.menu_with(ts(BASE), all_available());
        assert!(!labels(submenu(&rows, "Settings")).contains(&"Icon follows".to_string()));

        let config = Config {
            icon_follows: IconFollows::Profile("work".into()),
            ..Config::default()
        };
        let (multi, _rx) = core_for(two_profiles(), config, None);
        let rows = multi.menu_with(ts(BASE), all_available());
        let settings = submenu(&rows, "Settings");
        let heading = labels(settings)
            .iter()
            .position(|label| label == "Icon follows")
            .expect("Icon follows heading");
        let MenuRow::Radio {
            group,
            selected,
            options,
        } = &settings[heading + 1]
        else {
            panic!("expected the radio group after its heading");
        };
        assert_eq!(*group, RadioGroup::IconFollows);
        let names: Vec<&str> = options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(
            names,
            [
                "Most recent",
                "Highest usage",
                "\"default\" profile",
                "\"work\" profile"
            ]
        );
        assert_eq!(*selected, 3);
    }

    #[test]
    fn a_follows_setting_naming_a_gone_profile_shows_as_most_recent() {
        let config = Config {
            icon_follows: IconFollows::Profile("gone".into()),
            ..Config::default()
        };
        let (core, _rx) = core_for(two_profiles(), config, None);
        assert_eq!(core.icon_follows_choice(), 0);
    }

    #[test]
    fn picking_icon_follows_updates_the_shared_choice_and_wakes_the_poll_loop() {
        let (mut core, rx) = core_for(two_profiles(), Config::default(), None);
        let handle = core.settings.follows_handle();
        core.select_icon_follows(3);
        assert_eq!(handle.get(), IconFollows::Profile("work".into()));
        assert_eq!(rx.try_recv(), Ok(Wake::IconFollowsChanged));
        core.select_icon_follows(1);
        assert_eq!(handle.get(), IconFollows::Highest);
        // An index past the list (the profiles changed under an open menu)
        // changes nothing.
        core.select_icon_follows(9);
        assert_eq!(handle.get(), IconFollows::Highest);
    }

    #[test]
    fn with_two_profiles_the_tooltip_and_status_toast_cover_each() {
        let tooltip = tooltip_text(&two_profiles(), ts(BASE), false);
        assert!(
            tooltip.starts_with("● Profile: default\nSession: 42%"),
            "{tooltip}"
        );
        assert!(
            tooltip.contains("\n\n○ Profile: work\nSession: 80%"),
            "{tooltip}"
        );
        let status = status_message(&two_profiles(), ts(BASE), &summary_prefs(false, false));
        assert!(status.starts_with("default: You've used 42%"), "{status}");
        assert!(status.contains("\nwork: You've used 80%"), "{status}");

        let mut profiles = two_profiles();
        profiles.profiles[0].snapshot.weekly = Some(metric(Some(0.0), Some(BASE + 86400)));
        profiles.profiles[1].snapshot.session = Some(metric(Some(99.0), Some(BASE + 4 * 3600)));
        let status = status_message(&profiles, ts(BASE), &summary_prefs(true, true));
        let tooltip = tooltip_text(&profiles, ts(BASE), true);
        let (first, second) = tooltip.split_once("\n\n").unwrap();
        assert!(first.contains("Weekly quota should last until reset"));
        assert!(second.contains("Session may run out in under 1 min"));
        assert_eq!(
            status,
            "default: Session: 42%.\nWeekly: 0%, resets in 24h.\nwork: Session: 99%, resets in 4h.\nWeekly: 61%.\ndefault: Weekly: on pace.\nwork: Session left: under 1m."
        );
    }

    #[test]
    fn with_two_profiles_the_refresh_toast_names_the_profiles_that_moved() {
        let before = two_profiles();
        let mut after = two_profiles();
        after.profiles[1].snapshot.written_at = Some(ts(BASE));
        assert_eq!(
            refresh_message(&before, &after, ts(BASE)),
            "Updated — work: Session 80%, Weekly 61%"
        );
        assert_eq!(
            refresh_message(&after, &after, ts(BASE + 600)),
            "No new data — Claude Code last reported 10 min ago"
        );
    }

    #[test]
    fn profile_notifiers_track_each_profile_separately() {
        let mut notifiers = ProfileNotifiers::new();
        let thresholds = prefs(&[50, 75, 90]);
        let reading = |default: f64, work: f64| {
            let mut snapshot = two_profiles();
            snapshot.profiles[0].snapshot.session = Some(metric(Some(default), None));
            snapshot.profiles[1].snapshot.session = Some(metric(Some(work), None));
            snapshot
        };
        // The first reading is each profile's baseline.
        assert!(
            notifiers
                .usage_alerts(&reading(42.0, 80.0), &thresholds)
                .is_empty()
        );
        // `work` crossing 90% alerts for `work` only, named.
        let alerts = notifiers.usage_alerts(&reading(42.0, 91.0), &thresholds);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].threshold, 90);
        assert_eq!(alerts[0].profile.as_deref(), Some("work"));
        // `default` crossing 50% is its own crossing; `work` stays quiet.
        let alerts = notifiers.usage_alerts(&reading(55.0, 91.0), &thresholds);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].profile.as_deref(), Some("default"));
        assert!(
            notifiers
                .usage_alerts(&reading(55.0, 91.0), &thresholds)
                .is_empty()
        );
    }

    /// Every window's alerts on, at `thresholds`.
    fn prefs(thresholds: &[u8]) -> NotifyPrefs {
        NotifyPrefs {
            thresholds: thresholds.to_vec(),
            on_reset: true,
            weekly: true,
            models: true,
            show_usage_forecast: false,
            concise_notifications: false,
        }
    }

    #[test]
    fn without_a_session_limit_only_the_weekly_window_alerts() {
        let mut notifiers = ProfileNotifiers::new();
        let at = |weekly: f64| UsageSnapshot {
            weekly: Some(metric(Some(weekly), Some(BASE + 86_400))),
            ..UsageSnapshot::default()
        };
        assert!(
            notifiers
                .usage_alerts(&at(10.0), &prefs(&[50, 90]))
                .is_empty()
        );
        let windows: Vec<_> = notifiers
            .usage_alerts(&at(55.0), &prefs(&[50, 90]))
            .into_iter()
            .map(|a| (a.window, a.threshold))
            .collect();
        assert_eq!(windows, vec![(UsageWindow::Weekly, 50)]);
    }

    #[test]
    fn weekly_and_model_windows_alert_on_their_own_crossings() {
        let mut notifiers = ProfileNotifiers::new();
        let at = |session: f64, weekly: f64, model: f64| UsageSnapshot {
            session: Some(metric(Some(session), Some(BASE))),
            weekly: Some(metric(Some(weekly), Some(BASE + 86_400))),
            scoped: vec![fable(model, Some(BASE + 3600))],
            ..UsageSnapshot::default()
        };
        assert!(
            notifiers
                .usage_alerts(&at(10.0, 10.0, 10.0), &prefs(&[50, 90]))
                .is_empty()
        );

        let alerts = notifiers.usage_alerts(&at(10.0, 55.0, 91.0), &prefs(&[50, 90]));
        let windows: Vec<_> = alerts
            .iter()
            .map(|a| (a.window.clone(), a.threshold))
            .collect();
        assert_eq!(
            windows,
            vec![
                (UsageWindow::Weekly, 50),
                (UsageWindow::Scoped("Fable".into()), 90),
            ]
        );
        assert_eq!(alerts[0].summary(), "Claude weekly usage 55%");
        assert_eq!(alerts[0].resets_at, Some(ts(BASE + 86_400)));
        assert_eq!(alerts[1].summary(), "Claude Fable weekly usage 91%");
        assert!(
            alerts[1]
                .body(ts(0))
                .starts_with("The Fable weekly window is above 90%.")
        );
        // Each window has its own notification slot.
        assert_ne!(alerts[0].slot(), alerts[1].slot());
    }

    #[test]
    fn switched_off_windows_stay_quiet_and_stay_quiet_when_switched_back_on() {
        let mut notifiers = ProfileNotifiers::new();
        let off = NotifyPrefs {
            weekly: false,
            models: false,
            ..prefs(&[50])
        };
        let at = |percent: f64| UsageSnapshot {
            weekly: Some(metric(Some(percent), Some(BASE))),
            scoped: vec![fable(percent, Some(BASE))],
            ..UsageSnapshot::default()
        };
        assert!(notifiers.usage_alerts(&at(10.0), &off).is_empty());
        assert!(notifiers.usage_alerts(&at(60.0), &off).is_empty());
        // The crossing happened while they were off; turning them on does
        // not replay it.
        assert!(notifiers.usage_alerts(&at(61.0), &prefs(&[50])).is_empty());
    }

    #[test]
    fn profile_notifiers_with_one_profile_name_nothing() {
        let mut notifiers = ProfileNotifiers::new();
        let at = |percent: f64| UsageSnapshot {
            session: Some(metric(Some(percent), None)),
            ..UsageSnapshot::default()
        };
        assert!(notifiers.usage_alerts(&at(10.0), &prefs(&[50])).is_empty());
        let alerts = notifiers.usage_alerts(&at(60.0), &prefs(&[50]));
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].profile, None);
    }

    #[test]
    fn profile_notifiers_find_the_earliest_reset_across_profiles() {
        let mut notifiers = ProfileNotifiers::new();
        let mut snapshot = two_profiles();
        snapshot.profiles[0].snapshot.session = Some(metric(Some(10.0), Some(BASE + 900)));
        snapshot.profiles[1].snapshot.session = Some(metric(Some(10.0), Some(BASE + 300)));
        notifiers.usage_alerts(&snapshot, &prefs(&[50]));
        assert!(notifiers.reset_alerts(&snapshot, ts(BASE), true).is_empty());
        assert_eq!(notifiers.deadline(), Some(ts(BASE + 300)));
        let alerts = notifiers.reset_alerts(&snapshot, ts(BASE + 300), true);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].profile.as_deref(), Some("work"));
    }

    #[test]
    fn the_menu_slots_scoped_rows_between_weekly_and_freshness() {
        let mut snapshot = timeless(SnapshotState::Fresh);
        snapshot.scoped = vec![fable(71.0, None)];
        snapshot.scoped_fetched_at = Some(ts(BASE - 60));
        let (core, _rx) = core_for(snapshot, Config::default(), None);
        let rows = core.menu_with(ts(BASE), all_available());
        assert_eq!(
            &labels(&rows)[..4],
            &[
                "Session: 42%",
                "Weekly: 61%",
                "Fable weekly: 71%",
                "Updated by Claude Code CLI 1 min ago",
            ]
        );
        assert!(matches!(rows[2], MenuRow::Info { .. }));
    }

    #[test]
    fn the_menu_opens_with_the_three_info_rows_and_ends_with_the_actions() {
        let (core, _rx) = core_for(timeless(SnapshotState::Fresh), Config::default(), None);
        let rows = core.menu_with(ts(BASE), all_available());
        assert_eq!(
            labels(&rows),
            vec![
                "Session: 42%",
                "Weekly: 61%",
                "Updated by Claude Code CLI 1 min ago",
                "---",
                "Settings",
                "Check for new data",
                "Quit",
            ]
        );
        // The first three are labels, not controls.
        assert!(matches!(rows[0], MenuRow::Info { .. }));
        assert!(matches!(rows[1], MenuRow::Info { .. }));
        assert!(matches!(rows[2], MenuRow::Info { .. }));
        assert_eq!(
            rows[5],
            MenuRow::action("Check for new data", MenuAction::Refresh)
        );
        assert_eq!(rows[6], MenuRow::action("Quit", MenuAction::Quit));
    }

    #[test]
    fn the_install_row_appears_only_while_there_is_no_data() {
        for state in [SnapshotState::Fresh, SnapshotState::Stale] {
            let (core, _rx) = core_for(timeless(state.clone()), Config::default(), None);
            let rows = core.menu_with(ts(BASE), all_available());
            assert!(
                !labels(&rows).contains(&"Install hook".to_string()),
                "{state:?} must not offer the install item"
            );
        }

        let (core, _rx) = core_for(
            snapshot(SnapshotState::Missing, None),
            Config::default(),
            None,
        );
        let rows = core.menu_with(ts(BASE), all_available());
        // Directly under the diagnosis row it explains.
        assert_eq!(
            rows[3],
            MenuRow::action("Install hook", MenuAction::InstallHook)
        );
    }

    #[test]
    fn the_update_row_appears_once_a_release_is_found() {
        let (core, _rx) = core_for(timeless(SnapshotState::Fresh), Config::default(), None);
        assert!(
            !labels(&core.menu_with(ts(BASE), all_available()))
                .iter()
                .any(|label| label.contains("Update available")),
            "nothing to advertise before the checker runs"
        );

        let update = Update {
            version: "0.2.0".into(),
            url: "https://example.test/releases/tag/v0.2.0".into(),
        };
        core.settings.update.set(Some(update.clone()));
        let rows = core.menu_with(ts(BASE), all_available());
        // Between the separator and the `Settings` submenu, and clickable.
        assert_eq!(
            rows[4],
            MenuRow::action(update.label(), MenuAction::OpenUrl(update.url.clone()))
        );
    }

    #[test]
    fn the_restart_row_appears_once_the_binary_on_disk_is_replaced() {
        let (core, _rx) = core_for(timeless(SnapshotState::Fresh), Config::default(), None);
        assert!(
            !labels(&core.menu_with(ts(BASE), all_available()))
                .contains(&RESTART_TO_UPDATE_LABEL.to_string()),
            "nothing to restart into before an upgrade lands"
        );

        core.settings
            .restart
            .set(Some(PathBuf::from("/usr/local/bin/claude-usage-tray")));
        let rows = core.menu_with(ts(BASE), all_available());
        // The same slot the update row occupies: after the separator, above
        // `Settings`, and clickable.
        assert_eq!(
            rows[4],
            MenuRow::action(RESTART_TO_UPDATE_LABEL, MenuAction::RestartToUpdate)
        );
    }

    /// A binary already sitting on disk outranks a link to go and download
    /// one. Showing both would ask the user to choose between "update" and
    /// "update", where only one of them finishes the job.
    #[test]
    fn the_restart_row_replaces_the_update_row_when_both_apply() {
        let (core, _rx) = core_for(timeless(SnapshotState::Fresh), Config::default(), None);
        let update = Update {
            version: "0.2.0".into(),
            url: "https://example.test/releases/tag/v0.2.0".into(),
        };
        core.settings.update.set(Some(update.clone()));
        core.settings
            .restart
            .set(Some(PathBuf::from("/usr/local/bin/claude-usage-tray")));

        let rows = core.menu_with(ts(BASE), all_available());
        let labels = labels(&rows);
        assert!(labels.contains(&RESTART_TO_UPDATE_LABEL.to_string()));
        assert!(
            !labels
                .iter()
                .any(|label| label.contains("Update available")),
            "both rows at once: {labels:?}"
        );
        assert_eq!(
            rows[4],
            MenuRow::action(RESTART_TO_UPDATE_LABEL, MenuAction::RestartToUpdate)
        );
    }

    /// Clicking with an empty slot must be a no-op rather than a panic or a
    /// spawn of something unnamed. (The successful path spawns a process, so
    /// it is verified live rather than here.)
    #[test]
    fn restarting_with_nothing_recorded_does_nothing() {
        let (mut core, _rx) = core_for(timeless(SnapshotState::Fresh), Config::default(), None);
        core.activate(&MenuAction::RestartToUpdate);
        assert!(core.settings.restart.get().is_none());
    }

    #[test]
    fn the_settings_submenu_lists_every_control_in_order() {
        let (core, _rx) = core_for(timeless(SnapshotState::Fresh), Config::default(), None);
        let rows = core.menu_with(ts(BASE), all_available());
        assert_eq!(
            labels(submenu(&rows, "Settings")),
            vec![
                "Launch at login",
                "---",
                "Notifications",
                "---",
                "Refresh interval",
                "<radio>",
                "---",
                "Icon style",
                "<radio>",
                "---",
                "Check for updates",
                "Refresh usage via Claude CLI",
                "Show usage forecast",
                "Use concise notifications",
            ]
        );
    }

    #[test]
    fn the_radio_groups_offer_every_choice_and_mark_the_configured_one() {
        let config = Config {
            refresh_secs: REFRESH_CHOICES[1],
            icon_style: IconStyle::MonoLight,
            ..Config::default()
        };
        let (core, _rx) = core_for(timeless(SnapshotState::Fresh), config, None);
        let rows = core.menu_with(ts(BASE), all_available());
        let settings = submenu(&rows, "Settings");

        match &settings[5] {
            MenuRow::Radio {
                group,
                selected,
                options,
            } => {
                assert_eq!(*group, RadioGroup::RefreshInterval);
                assert_eq!(*selected, 1);
                assert_eq!(options.len(), REFRESH_CHOICES.len());
                assert_eq!(options[0].label, format!("{} s", REFRESH_CHOICES[0]));
            }
            other => panic!("expected the interval radio group, got {other:?}"),
        }
        match &settings[8] {
            MenuRow::Radio {
                group,
                selected,
                options,
            } => {
                assert_eq!(*group, RadioGroup::IconStyle);
                assert_eq!(*selected, IconStyle::MonoLight.choice());
                assert_eq!(options.len(), IconStyle::ALL.len());
            }
            other => panic!("expected the icon-style radio group, got {other:?}"),
        }
    }

    #[test]
    fn the_notifications_submenu_mirrors_the_configured_thresholds() {
        let mut config = Config::default();
        config.set_notifies_at(NOTIFY_THRESHOLDS[0], false);
        config.notify_on_reset = false;
        config.notify_models = false;
        let (core, _rx) = core_for(timeless(SnapshotState::Fresh), config, None);
        let rows = core.menu_with(ts(BASE), all_available());
        let notifications = submenu(submenu(&rows, "Settings"), "Notifications");

        assert_eq!(notifications.len(), NOTIFY_THRESHOLDS.len() + 5);
        assert_eq!(
            notifications[0],
            MenuRow::Check {
                label: format!("At {}%", NOTIFY_THRESHOLDS[0]),
                action: MenuAction::ToggleThreshold(NOTIFY_THRESHOLDS[0]),
                checked: false,
                enabled: true,
            }
        );
        assert_eq!(
            notifications[1],
            MenuRow::Check {
                label: format!("At {}%", NOTIFY_THRESHOLDS[1]),
                action: MenuAction::ToggleThreshold(NOTIFY_THRESHOLDS[1]),
                checked: true,
                enabled: true,
            }
        );
        assert!(matches!(
            notifications[NOTIFY_THRESHOLDS.len()],
            MenuRow::Separator
        ));
        assert_eq!(
            notifications[NOTIFY_THRESHOLDS.len() + 1],
            MenuRow::Check {
                label: "Alerts for weekly".into(),
                action: MenuAction::ToggleNotifyWeekly,
                checked: true,
                enabled: true,
            }
        );
        assert_eq!(
            notifications[NOTIFY_THRESHOLDS.len() + 2],
            MenuRow::Check {
                label: "Alerts for custom models".into(),
                action: MenuAction::ToggleNotifyModels,
                checked: false,
                enabled: true,
            }
        );
        assert!(matches!(
            notifications[NOTIFY_THRESHOLDS.len() + 3],
            MenuRow::Separator
        ));
        assert_eq!(
            notifications[NOTIFY_THRESHOLDS.len() + 4],
            MenuRow::Check {
                label: "When quota resets".into(),
                action: MenuAction::ToggleNotifyOnReset,
                checked: false,
                enabled: true,
            }
        );
    }

    #[test]
    fn an_unwritable_config_grays_every_persisted_control() {
        let (core, _rx) = core_for(timeless(SnapshotState::Fresh), Config::default(), None);
        let env = MenuEnv {
            can_persist: false,
            autostart_available: true,
            autostart_enabled: true,
        };
        let rows = core.menu_with(ts(BASE), env);
        let settings = submenu(&rows, "Settings");

        // Autostart is a separate capability: it stays usable, and reports the
        // state read from the platform rather than from the config mirror.
        assert_eq!(
            settings[0],
            MenuRow::Check {
                label: "Launch at login".into(),
                action: MenuAction::ToggleLaunchAtLogin,
                checked: true,
                enabled: true,
            }
        );
        for row in [&settings[5], &settings[8]] {
            match row {
                MenuRow::Radio { options, .. } => {
                    assert!(options.iter().all(|option| !option.enabled));
                }
                other => panic!("expected a radio group, got {other:?}"),
            }
        }
        for row in submenu(settings, "Notifications") {
            if let MenuRow::Check { enabled, label, .. } = row {
                assert!(!enabled, "{label} should be grayed");
            }
        }
        match &settings[10] {
            MenuRow::Check { label, enabled, .. } => {
                assert_eq!(label, "Check for updates");
                assert!(!enabled);
            }
            other => panic!("expected the update checkbox, got {other:?}"),
        }
    }

    #[test]
    fn an_unavailable_autostart_directory_grays_only_that_checkbox() {
        let (core, _rx) = core_for(timeless(SnapshotState::Fresh), Config::default(), None);
        let env = MenuEnv {
            can_persist: true,
            autostart_available: false,
            autostart_enabled: false,
        };
        let settings = submenu(&core.menu_with(ts(BASE), env), "Settings").to_vec();
        match &settings[0] {
            MenuRow::Check { enabled, .. } => assert!(!enabled),
            other => panic!("expected the autostart checkbox, got {other:?}"),
        }
        match &settings[10] {
            MenuRow::Check { enabled, .. } => assert!(enabled, "the rest stays usable"),
            other => panic!("expected the update checkbox, got {other:?}"),
        }
    }

    #[test]
    fn the_env_override_note_appears_only_while_the_environment_wins() {
        let (core, _rx) = core_for(timeless(SnapshotState::Fresh), Config::default(), None);
        assert!(
            !labels(submenu(
                &core.menu_with(ts(BASE), all_available()),
                "Settings"
            ))
            .iter()
            .any(|label| label.contains("CLAUDE_TRAY_POLL_SECS"))
        );

        let (core, _rx) = core_for(timeless(SnapshotState::Fresh), Config::default(), Some(7));
        let settings = submenu(&core.menu_with(ts(BASE), all_available()), "Settings").to_vec();
        // Right after the icon-style group, before the final separator.
        assert_eq!(
            settings[9],
            MenuRow::info("(CLAUDE_TRAY_POLL_SECS=7 is in effect)")
        );
    }

    #[test]
    fn a_restart_failure_body_is_the_last_stderr_line_without_the_program_prefix() {
        let stderr = "claude-usage-tray: could not check the old lock at /x\n\
                      claude-usage-tray: could not stop the running instance (pid 4)\n\n";
        assert_eq!(
            restart_failure_body(stderr),
            "could not stop the running instance (pid 4)"
        );
    }

    #[test]
    fn a_restart_failure_with_no_stderr_still_says_something_actionable() {
        let body = restart_failure_body("");
        assert!(!body.is_empty());
        assert!(body.contains("restart"), "got {body:?}");
    }

    #[test]
    fn watching_a_failing_child_reports_its_last_stderr_line() {
        let temp = crate::testutil::TempDir::new("watch-restart");
        let script = temp.path().join("fail.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'claude-usage-tray: boom' >&2\nexit 1\n",
        )
        .expect("write script");
        crate::testutil::set_mode(&script, 0o755);

        let (tx, rx) = std::sync::mpsc::channel();
        let Some(child) =
            crate::testutil::spawn_script(|| crate::instance::spawn_watched(&script, "unused"))
        else {
            return;
        };
        watch_restart(child, move |body| tx.send(body).expect("send"));
        let body = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a failing child must be reported");
        assert_eq!(body, "boom");
    }

    #[test]
    fn watching_a_child_that_already_reported_stays_silent() {
        let temp = crate::testutil::TempDir::new("watch-restart-reported");
        let script = temp.path().join("reported.sh");
        // Exit code 3 is EXIT_RESTART_REPORTED: the child says it has already
        // toasted the failure itself, so a second toast here would duplicate it.
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'claude-usage-tray: boom' >&2\nexit 3\n",
        )
        .expect("write script");
        crate::testutil::set_mode(&script, 0o755);

        let (tx, rx) = std::sync::mpsc::channel();
        let Some(child) =
            crate::testutil::spawn_script(|| crate::instance::spawn_watched(&script, "unused"))
        else {
            return;
        };
        watch_restart(child, move |body| tx.send(body).expect("send"));
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(10)).is_err(),
            "an already-reported failure must not be reported again"
        );
    }

    #[test]
    fn watching_a_succeeding_child_reports_nothing() {
        let temp = crate::testutil::TempDir::new("watch-restart-ok");
        let script = temp.path().join("ok.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").expect("write script");
        crate::testutil::set_mode(&script, 0o755);

        let (tx, rx) = std::sync::mpsc::channel();
        let Some(child) =
            crate::testutil::spawn_script(|| crate::instance::spawn_watched(&script, "unused"))
        else {
            return;
        };
        watch_restart(child, move |body| tx.send(body).expect("send"));
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(10)).is_err(),
            "a clean exit must not be reported"
        );
    }
}
