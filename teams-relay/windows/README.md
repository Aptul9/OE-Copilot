# TeamsRelay Windows

Tray app for a Windows PC that carries the local relay (`../app`), runs it, shows its state and updates both. C# 5 on .NET Framework 4.8, which Windows 11 has: nothing to install, no administrator rights.

| Folder | Content |
|---|---|
| `%LOCALAPPDATA%\Programs\TeamsRelay Windows` | program: the app, `takeover.ps1`, and `relay\` with `node.exe`, `dist\relay.cjs`, its packages, `calling\` with the scripts of the worker of the calls, `dist\teamsrelay-light.exe` and `dist\teamsrelay-calling.exe`. An update replaces all of it |
| data folder | `relay.env` and `state\`: the working folder of the relay. No update touches it |
| `%LOCALAPPDATA%\TeamsRelayWindows` | `settings.json`, `Logs\relay.log`, downloads, and the data folder `relay\` made at the first start when no other was chosen |

## Set up another PC

1. On that PC, download and open **TeamsRelay for Windows** from https://servizi.everbright.it/prodotti/. It needs no administrator rights. If Windows says it does not know the publisher: **More info**, **Run anyway**.
2. On the same PC, open https://teams.everbright.it and sign in. In the account menu choose **Add from another computer**, then press **Copy**.
3. In the window **Set up TeamsRelay** press **Paste**, check the name of the computer and press **Connect**.
4. A browser window opens: sign in to Teams with the account the site should show. Answer **Yes** to "Stay signed in?". It closes by itself.
5. The setup ends with **Connected as** and the address. The account shows on the site within a minute, and the icon near the clock is purple with a green check.

The window closed too early, or another site or account: right-click the icon near the clock, **Set up...**. The two lines show only once on the site: **New token** in its Settings makes new ones, and stops the PC that used the old ones.

## Install

`TeamsRelay-Windows-x64-Setup.exe` installs and starts the app at sign-in (HKCU `Run`). On a PC without a relay the app starts with the setup above. It asks the site about the token first (`GET /api/relay/browser`, which changes nothing), then makes the data folder with `relay.env`, push keys and API token, on the Rust engine and on Edge. The window opens by itself once; until the setup is done no relay runs. **Choose data folder...** in the menu points the app at the folder of a relay that is already there. Unattended:

```powershell
TeamsRelay-Windows-x64-Setup.exe /VERYSILENT /DATAFOLDER="C:\path\with\relay.env"   # /MERGETASKS=!startup
```

A silent first install does not start the app. Uninstalling leaves settings, logs and data.

## Handover from pm2

On a PC where pm2 runs the relay, install silently without `/DATAFOLDER`, so that no second relay starts, then:

```powershell
cd "$env:LOCALAPPDATA\Programs\TeamsRelay Windows"
powershell -NoProfile -ExecutionPolicy Bypass -File takeover.ps1 -DataFolder "C:\path\to\teamsrelay\app"
powershell -NoProfile -ExecutionPolicy Bypass -File takeover.ps1 -Undo
```

- Takeover: copies `relay.env`, `relay.db` (SQLite backup, checked), the pm2 list and `settings.json` to `%LOCALAPPDATA%\TeamsRelayWindows\takeover`, removes `teamsrelay` from pm2 (`pm2 save`), disables the scheduled task `TeamsRelay`, sets `RELAY_ENGINE=rust` and starts the app on that folder. A step that fails puts everything back.
- `-Undo` puts pm2, task, `relay.env` and settings back, turns the start of the app at sign-in off and has pm2 start its relay. `relay.db` stays the current one; `-RestoreDb` puts the copy back and loses what came in meanwhile.
- Other apps in pm2, such as `teamsrelay-fleet`, are started at sign-in by the same task: `-KeepTask` leaves it on.

`dist\` and `node_modules\` of the old relay are not touched.

## States

| Icon | Mark | When |
|---|---|---|
| purple and blue | green, check | `connected` |
| amber | dots | `connecting`, the relay is starting or starting again |
| orange | exclamation mark | `signin`, or a sign-in is under way, or the mail wants a sign-in |
| red | cross | `failed`, no heartbeat for 2 minutes, three stops in a row, data folder missing |
| grey | square | `offline`, not set up yet, stopped, or another relay without a status |

The state is `STATE_DIR/status.json`, which the relay writes at each change and at least every 30 seconds. `mail` in it (`ok`, `off`, `signin`, `failed`) shows as a line of its own in the menu. A balloon appears when a sign-in becomes needed or the relay fails, once until the next connection.

## Behaviour

- The relay runs hidden as `relay\node.exe --use-system-ca relay\dist\relay.cjs` in the data folder, so that Node trusts the certificate roots of Windows. `RELAY_ENGINE_DIR` names the engine executables of the same version, whatever `relay.env` says. The output goes to `relay.log` (2 MB, 4 older files), with the events of the app marked `tray:`.
- A relay that ends starts again after 2, 4, 8 seconds, up to 5 minutes; a minute of running resets the wait.
- Restart, Exit, an update and the uninstaller stop it with Ctrl+C and wait 15 seconds, then end it. The browser gets 5 more to write its profile, with the sign-in in it. The relay and everything it starts are in a job object: they also end if the app is killed.
- Another relay on the same state folder (`relay.lock`) is shown as such and never started twice. The app takes over a minute after it is gone, or at once with Restart.
- **Set up...** on a PC that has a relay replaces `SERVER_URL`, `SERVER_TOKEN` and, when changed, `HOST_LABEL` in `relay.env`, and nothing else. **Use another Teams account** also renames `state\` to `state-before-<time>` and signs in anew.
- The token of the site shows as dots in the setup, is taken off the clipboard once it is in `relay.env`, and is replaced by `(token)` in whatever is written to the log.
- **Sign in...** stops the relay, runs `relay.cjs login` and starts the relay again.
- **Use Node fallback** writes `RELAY_ENGINE=browser` in `relay.env`, or `rust` when turned off, leaves every other line as it is and restarts the relay.

## Updates

At start and every 4 hours the app reads `https://servizi.everbright.it/download/TeamsRelay-Windows-x64.json` (`version`, `sha256`, `bytes`, `commit`). A higher version is downloaded, checked against the SHA-256 and its manifest, and installed by itself, but not during a call (`busy` in `status.json`) or a sign-in: it then waits for their end, and the menu says so.

- A copy of the exe puts the new files beside the current ones, waits for the app to close and renames relay and program into place.
- The new version stays when its icon shows within 60 seconds and its relay, if it was not failing before, gets to `connected`, `signin` or `offline` within 5 minutes. Otherwise program and relay of before go back together, and that version is tried again only from the menu.
- A swap cut short by a power failure is completed or undone at the next start, from the version written in `relay\version.txt`.

Proxy and certificate roots are the ones of Windows.

Every push to `main` that touches `teams-relay/windows` or `teams-relay/app` is a release (`.github/workflows/teams-relay-windows.yml`). The version is `version.txt` plus the number of the CI run.

The package is a public download. `tools/check-package.mjs`, run by `tools/package.ps1`, refuses one with keys, tokens, `.env` files, databases, source maps, mail addresses or paths of the machine that built it.

## Development

PowerShell 7, Node 24, Rust (msvc), the C++ build tools with CMake, Inno Setup 6, Python for the update test.

```powershell
pwsh -NoProfile -File build.ps1 -Test                  # bin/TeamsRelay.Windows.exe and unit tests
pwsh -NoProfile -File tools/build-relay.ps1            # bin/relay, from ../app; Node.js pinned in the script
pwsh -NoProfile -File tools/package.ps1                # ZIP and version file in artifacts/release
pwsh -NoProfile -File tools/installer.ps1              # installer from that ZIP
pwsh -NoProfile -File tools/test-installer.ps1 -Setup artifacts/release/TeamsRelay-Windows-x64-Setup.exe
pwsh -NoProfile -File tools/update-smoke.ps1           # updates of the installed app against a local server
pwsh -NoProfile -File tools/test-takeover.ps1          # handover from a pm2 of its own, and back
pwsh -NoProfile -File tools/test-setup.ps1             # the setup window against a fake site, with pictures of its pages
pwsh -NoProfile -File tools/smoke.ps1 -Screenshots     # all states and the menu, on the desktop
pwsh -NoProfile -File tools/on-hidden-desktop.ps1 smoke.ps1   # the same without pictures, where nobody sees it
pwsh -NoProfile -File tools/icon-sheet.ps1 -OutputDir <folder>   # the icons at 100% and 200%, light and dark
```

`build.ps1` draws the icons with `tools/make-icons.ps1` from `../app/public/static/icon.svg`. The tests that install refuse to run where the app is installed already.
