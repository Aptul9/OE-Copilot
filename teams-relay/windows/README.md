# TeamsRelay Windows

Tray app that runs the local relay (`../app`, `dist/relay.cjs`) on a Windows PC, shows its state and updates itself. C# 5 on .NET Framework 4.8, which Windows 11 has: nothing to install, no administrator rights.

## Install

`TeamsRelay-Windows-x64-Setup.exe` installs in `%LOCALAPPDATA%\Programs\TeamsRelay Windows` and starts the app at sign-in (HKCU `Run`). The first time, **Choose relay folder...** in the menu asks for the built `teams-relay/app`. Unattended:

```powershell
TeamsRelay-Windows-x64-Setup.exe /VERYSILENT /RELAYDIR="C:\path\to\teams-relay\app"   # /NODE=path\node.exe, /MERGETASKS=!startup
```

Settings are in `%LOCALAPPDATA%\TeamsRelayWindows\settings.json`: `RelayFolder`, and `NodePath` when Node is neither in `PATH` nor in `%LOCALAPPDATA%\Programs\nodejs`. Uninstalling leaves them, the logs and the relay folder.

A PC where pm2 runs the relay: remove it from pm2 first (`npx pm2 delete teamsrelay; npx pm2 save`), and the scheduled task `TeamsRelay` with it. Otherwise whichever starts first keeps the state folder.

## States

| Icon | Mark | When |
|---|---|---|
| purple and blue | green, check | `connected` |
| amber | dots | `connecting`, the relay is starting or starting again |
| orange | exclamation mark | `signin`, or a sign-in is under way |
| red | cross | `failed`, no heartbeat for 2 minutes, three stops in a row, relay folder or Node missing |
| grey | square | `offline`, stopped, or another relay without a status |

The state is `STATE_DIR/status.json`, which the relay writes at each change and every 30 seconds. A balloon appears when a sign-in becomes needed or the relay fails, once until the next connection.

## Behaviour

- The relay runs hidden as `node --use-system-ca dist/relay.cjs` in its folder, so that Node trusts the certificate roots of Windows. Its output goes to `%LOCALAPPDATA%\TeamsRelayWindows\Logs\relay.log` (2 MB, 4 older files), with the events of the app marked `tray:`.
- A relay that ends starts again after 2, 4, 8 seconds, up to 5 minutes; a minute of running resets the wait.
- Restart, Exit, an update and the uninstaller stop it with Ctrl+C and wait 15 seconds, then end it. The relay and everything it starts are in a job object: they also end if the app is killed.
- Another relay on the same state folder (`relay.lock`) is shown as such and never started twice. The app takes over a minute after it is gone, or at once with Restart.
- **Sign in...** stops the relay, runs `node dist/relay.cjs login` (`npm run relay:login`) and starts the relay again.
- **Use Node fallback** writes `RELAY_ENGINE=browser` in `relay.env`, or `rust` when turned off, leaves every other line as it is and restarts the relay. The key is `EnvFile.EngineKey` in `src/RelayFiles.cs`.

## Updates

At start and every 4 hours the app reads `https://servizi.everbright.it/download/TeamsRelay-Windows-x64.json` (`version`, `sha256`, `bytes`, `commit`). A higher version is downloaded, checked against the SHA-256 and its manifest, and installed at once unless a sign-in is under way. A copy of the exe swaps the files after the app has closed. When the new version does not show its icon within 60 seconds, the previous files go back, the previous version starts, and that version is tried again only from the menu.

An update restarts the relay. It updates this app only, never the relay folder. Proxy and certificate roots are the ones of Windows.

To release: raise `AssemblyVersion` in `src/Program.cs` and push to `main` (`.github/workflows/teams-relay-windows.yml`).

## Development

PowerShell 7, Node, Inno Setup 6 for the installer, Python for the update test.

```powershell
pwsh -NoProfile -File build.ps1 -Test                  # bin/TeamsRelay.Windows.exe and unit tests
pwsh -NoProfile -File tools/smoke.ps1 -Screenshots     # the app with a fake relay, all states; its menu opens on the desktop
pwsh -NoProfile -File tools/icon-sheet.ps1 -OutputDir <folder>   # the icons at 100% and 200%, light and dark
pwsh -NoProfile -File tools/update-smoke.ps1           # updates against a local server
pwsh -NoProfile -File tools/package.ps1                # ZIP and version file in artifacts/release
pwsh -NoProfile -File tools/installer.ps1              # installer from that ZIP
pwsh -NoProfile -File tools/test-installer.ps1 -Setup artifacts/release/TeamsRelay-Windows-x64-Setup.exe
```

`build.ps1` draws the icons with `tools/make-icons.ps1` from `../app/public/static/icon.svg`.
