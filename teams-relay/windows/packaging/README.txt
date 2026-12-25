TeamsRelay Windows (x64)

Tray app that runs the TeamsRelay local relay on this PC and shows its state.
Extract the complete ZIP to a folder of your own, then open
TeamsRelay.Windows.exe. TeamsRelay-Windows-x64-Setup.exe does the same and
also starts it at sign-in; no administrator rights are needed.

Requirements:
- Windows 10/11 x64 with .NET Framework 4.8 (part of Windows).
- Node.js 24 and the folder of the relay (teams-relay/app, built).

Settings and logs are in %LOCALAPPDATA%\TeamsRelayWindows. Removing the app
leaves them, and the relay folder, as they are.

package-manifest.json names the source commit and the SHA-256 of each file.
