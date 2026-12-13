# Display modes

Chrome of a profile runs on one of three displays. The display is chosen only when a command has to launch Chrome. A running Chrome is reused whatever display it is on, except by `profile start-profile` with an explicit `--display`.

## Resolution

The launch target comes from `decide_launch_target` (`src/display.rs`). It depends only on its inputs:

| Mode | `wayland_display` set | sellaite found | Target |
| --- | --- | --- | --- |
| `host` | any | any | host display |
| `sellaite` | yes | any | configured socket (error if missing) |
| `sellaite` | no | yes | on-demand sellaite |
| `sellaite` | no | no | error |
| `auto` | yes | any | configured socket (error if missing) |
| `auto` | no | yes (Linux) | on-demand sellaite |
| `auto` | no | no, or macOS | host display |

The mode is `--display` of `profile start-profile`, else `CHROME_DEVTOOLS_DISPLAY` for a profile without `wayland_display`, else `auto` (`default_display_mode_for`). `--display` is not passed to the daemon, so a daemon that relaunches Chrome after a host window was closed uses the default mode. sellaite is `CHROME_DEVTOOLS_SELLAITE_COMMAND` (empty disables it; a value that is not found is an error), else `sellaite` in `PATH` on Linux.

## On-demand sellaite

`launch_chrome` spawns `chrome-devtools daemon run-sellaite-chrome --profile <name> --port <port>` with `own_scope_command(..., "chrome")` and its own process group. The supervisor:

1. runs `sellaite mcp serve-mcp` with piped stdin and stdout, and stderr going to the Chrome log;
2. sends `initialize`, `notifications/initialized` and `tools/call start_desktop {"width":1920,"height":1080,"xwayland":false}`;
3. reads `Id`, `XdgRuntimeDir` and `WaylandDisplay` from the JSON in `result.content[0].text` (`structuredContent` as fallback);
4. launches Chrome with the standard flags, `CHROME_DEVTOOLS_CHROME_EXTRA_ARGS`, then `--ozone-platform=wayland`, with `WAYLAND_DISPLAY=<XdgRuntimeDir>/<WaylandDisplay>` and without `DISPLAY`;
5. writes `~/.cache/chrome-devtools/daemons/<profile>.sellaite.json` (`DesktopId`, `XdgRuntimeDir`, `WaylandDisplay`, `SupervisorPid`, `ChromePid`) atomically;
6. waits for Chrome. On SIGTERM or SIGINT it sends SIGTERM to Chrome and kills it after 10 seconds. If sellaite exits first, it stops Chrome;
7. closes sellaite's stdin, which makes sellaite stop the desktop, waits for sellaite to exit (killing it after 15 seconds), and removes the record.

The supervisor's command line holds neither `--user-data-dir` nor `--remote-debugging-port`. So `profile stop-profile` (`pkill -f --user-data-dir=...`) and the running-Chrome scan hit Chrome only, and teardown follows from Chrome's exit. The supervisor is in the Chrome scope, so stopping or upgrading the daemon leaves it, the desktop and Chrome running.

`launch_chrome` polls the DevTools port and the spawned child together. If the supervisor exits before the port answers, or a directly launched Chrome exits with a failure, the launch fails at once with the last lines of the Chrome log. A successful child is reaped by a background thread, so a long-running daemon keeps no zombie.

## Finding the profile's Chrome

The running-Chrome scan and `profile stop-profile` match `--user-data-dir=<dir>` as a whole argument (`cmdline_has_arg`, and an escaped `pkill -f` pattern ending in `( |$)`), so a profile never matches the Chrome of a profile whose directory merely starts with the same path (`conao3` and `conao3-screen`).

## Display detection

`running_display` reports `sellaite` with the desktop when a record exists whose `SupervisorPid` still runs `run-sellaite-chrome` (a zombie or a reused pid does not count; a stale record is removed). Otherwise it looks at the command line of the browser process of the profile: `--ozone-platform=wayland` means `sellaite` (a configured socket), anything else means `host`.

## Switching

`profile start-profile --display <mode>` on a Chrome on another display:

1. stops the daemon, through `stop_daemon(profile, force)`, so the existing session guard refuses while sessions exist;
2. checks that the new target resolves, so a missing sellaite leaves the running Chrome alone;
3. stops Chrome and waits until no browser process and no live sellaite record remain, sending SIGKILL halfway through the 30 second limit, then removes the stale port file;
4. launches Chrome on the new display while holding the profile lock;
5. starts the daemon again if one was running.

When Chrome is not running but a daemon is, the daemon is stopped with `force` (its sessions belong to the dead Chrome) and started again after the launch. This keeps the CLI from racing the daemon's own self-heal.
