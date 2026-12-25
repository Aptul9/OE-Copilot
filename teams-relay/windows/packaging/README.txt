TeamsRelay Windows (x64)

Tray app that runs the TeamsRelay local relay on this PC, shows its state and
keeps itself and the relay up to date. The relay is in relay\, with its own
Node.js: nothing else to install. The sign-in opens in Microsoft Edge, which
Windows has. At the first start a small window asks for the two lines that the
site shows under "Add from another computer".

TeamsRelay-Windows-x64-Setup.exe installs it for the current user, without
administrator rights, and starts it at sign-in. Without the setup: extract the
complete ZIP to a folder of your own and open TeamsRelay.Windows.exe.

Data: relay.env and state\ are in %LOCALAPPDATA%\TeamsRelayWindows\relay, or
in the folder chosen from the menu. Settings and logs of the app are in
%LOCALAPPDATA%\TeamsRelayWindows. Removing the app leaves all of them.

takeover.ps1 takes over a relay that pm2 runs on this PC, and gives it back
with -Undo. Its first lines say how.

package-manifest.json names the source commit and the SHA-256 of each file.
relay\node.LICENSE.txt and the LICENSE files in relay\node_modules are the
licences of Node.js and of the packages.
