# @patrickdappollonio/claude-usage-tray

A minimal tray icon that shows your Claude Code subscription usage: the 5-hour
session percentage and the 7-day weekly percentage, with reset times. It lives
in the Linux system tray (StatusNotifierItem) and in the macOS menu bar.

This package ships prebuilt binaries for `linux-x64`, `linux-arm64`,
`darwin-x64` and `darwin-arm64`. The Linux ones are statically linked.

## Usage

Run it without installing:

```sh
npx @patrickdappollonio/claude-usage-tray
```

Or install it globally:

```sh
npm install -g @patrickdappollonio/claude-usage-tray
claude-usage-tray hook install   # wire up the Claude Code statusline
claude-usage-tray                # run the tray
```

`hook install` records the **absolute path** of the binary it was run from, so
re-run it after upgrading the package.

## Requirements

- Linux with a StatusNotifierItem host: KDE Plasma, XFCE 4.16+, LXQt, Cinnamon
  or MATE work out of the box. GNOME needs the
  [AppIndicator and KStatusNotifierItem Support](https://extensions.gnome.org/extension/615/appindicator-support/)
  extension.
- Or macOS 12 or newer, where the icon goes in the menu bar. Notifications are
  best effort here: npm ships the bare binary, and macOS only delivers
  notifications properly on behalf of an app bundle. For real Notification
  Center banners, grab the `.app` from the
  [releases page](https://github.com/patrickdappollonio/claude-usage-tray/releases/latest)
  instead. Everything else behaves the same.
- Claude Code >= 2.1.80 (the version that added `rate_limits` to the statusline
  JSON), on a Pro, Max, Ultra or Team subscription account.

## How usage refreshes

The tray reads local statusline and cache data. By default it also asks
Claude Code for a usage report every ten minutes and when you click
**Check for new data**. Claude Code handles your credentials and contacts
Anthropic using your existing login.

For local checks only, turn off **Refresh usage via Claude CLI** and
**Check for updates** in Settings. The latter controls daily GitHub release checks.

Full documentation:
<https://github.com/patrickdappollonio/claude-usage-tray>

## License

MIT. See `LICENSE`.
