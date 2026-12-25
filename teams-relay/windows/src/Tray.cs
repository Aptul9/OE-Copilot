using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.IO;
using System.Net.Http;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Threading;
using System.Threading.Tasks;
using System.Windows.Forms;
using Microsoft.Win32;

namespace TeamsRelayWindows
{
    public sealed class Tray : ApplicationContext
    {
        public const string Site = "https://teams.everbright.it";
        const string CheckLabel = "Check for updates";

        [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr FindWindow(string name, string title);
        [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr window);

        readonly Storage storage;
        readonly SingleInstance instance;
        readonly UpdateStart update;
        readonly RelayHost host;
        readonly NotifyIcon icon;
        readonly System.Windows.Forms.Timer timer = new System.Windows.Forms.Timer { Interval = 500 };
        readonly System.Windows.Forms.Timer updateTimer = new System.Windows.Forms.Timer { Interval = 5000 };
        readonly BalloonGate balloons = new BalloonGate();
        readonly HttpClient http = Updater.Client();
        readonly MenuItem state, mail, detail, setUp, signIn, restart, check, fallback;
        RelayView view = new RelayView();
        readonly DateTime opened = DateTime.UtcNow;
        Probation probation;
        SetupWindow setup;
        string iconShown = "", logged = "", checkText = CheckLabel;
        bool updating, exiting, ready, postponed, asked;

        public int ExitCode { get; private set; }

        public Tray(Storage storage, SingleInstance instance, UpdateStart update)
        {
            this.storage = storage;
            this.instance = instance;
            this.update = update;
            string program = Path.GetDirectoryName(InstallSupport.Exe);
            // not while an update is on trial: its helper still needs what lies beside
            if (update.Updated.Length == 0 && FileSwap.Heal(program, Updater.Current.ToString(3))) storage.Log("relay_healed", "an update was cut short");
            if (update.RelayWorked) probation = new Probation(DateTime.UtcNow);
            host = new RelayHost(storage, new RelayPackage(program));
            state = new MenuItem { Enabled = false };
            mail = new MenuItem { Enabled = false };
            detail = new MenuItem { Enabled = false };
            setUp = new MenuItem("Set up...", delegate { OpenSetup(); });
            signIn = new MenuItem("Sign in...", delegate { host.SignIn(); });
            restart = new MenuItem("Restart", delegate { host.Restart(); });
            check = new MenuItem(CheckLabel, async delegate { await CheckForUpdate(true); });
            fallback = new MenuItem("Use Node fallback", delegate { host.UseFallback(!view.Fallback); });
            var menu = new ContextMenu(new[] {
                state, mail, detail, new MenuItem("-"),
                setUp, signIn, restart, check, fallback, new MenuItem("Choose data folder...", delegate { ChooseFolder(); }), new MenuItem("-"),
                new MenuItem("Open teams.everbright.it", delegate { Open(Site, ""); }),
                new MenuItem("Open log", delegate { Open("notepad.exe", "\"" + storage.Output.FilePath + "\""); }), new MenuItem("-"),
                new MenuItem("Exit", delegate { Exit(); })
            });
            menu.Popup += delegate { FillMenu(); };
            icon = new NotifyIcon { ContextMenu = menu };
            icon.DoubleClick += delegate { Open(Site, ""); };
            ShowState();
            icon.Visible = true;
            if (update.Failed.Length > 0)
            {
                RelaySettings settings = storage.LoadSettings();
                settings.RefusedVersion = update.Failed;
                storage.SaveSettings(settings);
                checkText = "Update to " + update.Failed + " failed, try again";
            }
            timer.Tick += delegate { Tick(); };
            timer.Start();
            updateTimer.Tick += async delegate { updateTimer.Interval = (int)Updater.CheckEvery.TotalMilliseconds; await CheckForUpdate(false); };
            if (probation == null) updateTimer.Start();
            SystemEvents.SessionEnding += SessionEnding;
            host.Start();
        }

        // sign-out or shutdown: the relay gets the time Windows gives this app
        void SessionEnding(object sender, SessionEndingEventArgs e) { host.End(); host.Ended.WaitOne(4000); }

        void Tick()
        {
            if (!ready)
            {
                ready = true;
                Tell("");
                if (probation == null) Tell(Updater.WorksSuffix);
            }
            if (host.Ended.WaitOne(0)) { ExitThread(); return; }
            if (instance.Exit.WaitOne(0)) Exit();
            if (instance.Show.WaitOne(0) && !exiting) ShowMenu();
            view = RelayView.From(host.Facts, DateTime.UtcNow);
            ShowState();
            if (logged != view.Title) { logged = view.Title; storage.Log("state", view.Title); }
            if (postponed && !Occupied) { postponed = false; updateTimer.Interval = 10000; }
            if (probation != null && !exiting) Try();
            if (probation == null && !exiting && setup == null && balloons.Needed(view)) Balloon();
            if (probation == null && !exiting && ready && !asked) OfferSetup();
        }

        // The helper of the update waits for these
        void Tell(string suffix)
        {
            EventWaitHandle waiting;
            if (update.ReadyEvent.Length > 0 && EventWaitHandle.TryOpenExisting(update.ReadyEvent + suffix, out waiting)) using (waiting) waiting.Set();
        }

        // A new version whose relay does not work leaves its place to the one before
        void Try()
        {
            Verdict verdict = probation.Judge(view, DateTime.UtcNow);
            if (verdict == Verdict.Wait) return;
            probation = null;
            if (verdict == Verdict.Good) { Tell(Updater.WorksSuffix); updateTimer.Start(); return; }
            storage.Log("update_relay_failed", view.Title + ": " + view.Detail);
            ExitCode = Updater.RelayGivenUp;
            Exit();
        }

        string Setting(string key) { return EnvFile.Read(DataFolder.EnvPath(storage.DataFolder(storage.LoadSettings())), key) ?? ""; }

        // Once on a PC that joined no site yet, by itself; afterwards from the menu
        void OfferSetup()
        {
            if (host.Facts.Phase == HostPhase.Stopped) return;
            asked = true;
            RelaySettings settings = storage.LoadSettings();
            if (settings.SetupShown || view.OtherRelay || view.Unusable || Setting(EnvFile.TokenKey).Length > 0) return;
            OpenSetup();
        }

        void OpenSetup()
        {
            if (setup != null) { setup.Activate(); return; }
            RelaySettings settings = storage.LoadSettings();
            settings.SetupShown = true;
            storage.SaveSettings(settings);
            string site = Setting(EnvFile.UrlKey), computer = Setting(EnvFile.ComputerKey);
            Uri joined;
            var start = new SetupStart
            {
                Joined = Setting(EnvFile.TokenKey).Length > 0 && Uri.TryCreate(site, UriKind.Absolute, out joined), Site = site,
                Account = host.Facts.Status != null ? host.Facts.Status.Account : "", Computer = computer.Length > 0 ? computer : Environment.MachineName
            };
            start.AtSignIn = !start.Joined || InstallSupport.StartsAtSignIn();
            HttpClient client = SiteCheck.Client();
            var actions = new SetupActions
            {
                Check = (lines, cancel) => SiteCheck.Run(client, lines, cancel), Apply = host.SetUp, SignIn = host.SignIn, Facts = () => host.Facts,
                StartAtSignIn = on => InstallSupport.StartAtSignIn(on, InstallSupport.Exe), OpenSite = address => Open(address, ""), ForgetToken = ForgetToken
            };
            setup = new SetupWindow(start, actions, Icon.ExtractAssociatedIcon(InstallSupport.Exe));
            setup.FormClosed += delegate { client.Dispose(); setup.Dispose(); setup = null; };
            setup.Show();
            setup.Activate();
        }

        static void ForgetToken(string token)
        {
            try { if (Clipboard.GetText().Contains(token)) Clipboard.Clear(); }
            catch (ExternalException) { }
        }

        void Balloon()
        {
            string title = view.State != TrayState.SignIn && view.MailSignIn ? view.Mail : view.Title;
            storage.Log("notice", title);
            string text = view.Icon == TrayState.SignIn ? "Right-click the icon and choose Sign in..." : view.Detail.Length > 0 ? view.Detail : "Right-click the icon and choose Open log.";
            icon.ShowBalloonTip(10000, "TeamsRelay: " + title, text, view.Icon == TrayState.SignIn ? ToolTipIcon.Warning : ToolTipIcon.Error);
        }

        static string Short(string text, int length) { return text.Length <= length ? text : text.Substring(0, length - 3) + "..."; }

        static void Set(MenuItem item, string text) { if (item.Text != text) item.Text = text; }

        string Title { get { return exiting ? "Stopping" : view.Title.Length > 0 ? view.Title : "Starting"; } }

        // Only as the menu opens: items that come and go under an open menu would move the ones about to be clicked
        void FillMenu()
        {
            view = RelayView.From(host.Facts, DateTime.UtcNow);
            Set(state, Short(Title, 80).Replace("&", "&&"));
            Set(mail, view.Mail);
            mail.Visible = !exiting && view.Mail.Length > 0;
            Set(detail, Short(view.Detail, 110).Replace("&", "&&"));
            detail.Visible = !exiting && view.Detail.Length > 0;
            setUp.Enabled = !exiting && !view.OtherRelay && !view.Busy && probation == null;
            signIn.Enabled = !exiting && !view.NotSetUp && !view.Unusable && !view.OtherRelay && !view.SigningIn;
            restart.Enabled = !exiting && !view.NotSetUp;
            fallback.Enabled = signIn.Enabled;
            fallback.Checked = view.Fallback;
            ShowCheck();
        }

        void ShowCheck()
        {
            Set(check, view.Busy && !postponed ? CheckLabel + " (not during a call)" : checkText);
            check.Enabled = !updating && !exiting && !view.Busy;
        }

        void ShowState()
        {
            // NotifyIcon refuses more than 63 characters
            string tip = Short("TeamsRelay: " + Title + (view.OtherRelay ? " (not by this app)" : ""), 63);
            if (icon.Text != tip) icon.Text = tip;
            TrayState shown = exiting ? TrayState.Stopped : view.Title.Length > 0 ? view.Icon : TrayState.Connecting;
            int size = IconSize();
            string key = shown + " " + size;
            if (key == iconShown) return;
            Icon previous = icon.Icon;
            icon.Icon = LoadIcon(shown, size);
            iconShown = key;
            if (previous != null) previous.Dispose();
        }

        // The size for the screen of the taskbar, which can differ from the one this app started on
        static int IconSize()
        {
            IntPtr taskbar = FindWindow("Shell_TrayWnd", null);
            uint dpi = taskbar == IntPtr.Zero ? 0 : GetDpiForWindow(taskbar);
            return dpi == 0 ? SystemInformation.SmallIconSize.Width : (int)Math.Round(16 * dpi / 96.0);
        }

        public static Icon LoadIcon(TrayState state, int size)
        {
            using (Stream stream = Assembly.GetExecutingAssembly().GetManifestResourceStream("TeamsRelayWindows." + state.ToString().ToLowerInvariant() + ".ico"))
                return new Icon(stream, size, size);
        }

        // NotifyIcon opens its menu only from its own mouse message
        void ShowMenu()
        {
            MethodInfo open = typeof(NotifyIcon).GetMethod("ShowContextMenu", BindingFlags.Instance | BindingFlags.NonPublic);
            if (open != null) open.Invoke(icon, null);
        }

        void Open(string target, string arguments)
        {
            try { using (Process.Start(new ProcessStartInfo { FileName = target, Arguments = arguments, UseShellExecute = true })) { } }
            catch (System.ComponentModel.Win32Exception exception) { storage.Log("open_failed", target + ": " + exception.Message); }
        }

        void ChooseFolder()
        {
            using (var dialog = new FolderBrowserDialog { Description = "Data folder of the relay: the one with relay.env and state in it", ShowNewFolderButton = false })
            {
                if (dialog.ShowDialog() != DialogResult.OK) return;
                string wrong = DataFolder.Problem(dialog.SelectedPath);
                if (wrong.Length > 0) { MessageBox.Show(wrong + ".", "TeamsRelay", MessageBoxButtons.OK, MessageBoxIcon.Warning); return; }
                RelaySettings settings = storage.LoadSettings();
                settings.DataFolder = dialog.SelectedPath;
                storage.SaveSettings(settings);
                host.Restart();
            }
        }

        void Exit()
        {
            if (exiting) return;
            exiting = true;
            if (setup != null) setup.Close();
            ShowState();
            host.End();
        }

        bool Occupied { get { return view.Busy || view.SigningIn || setup != null; } }

        // Until the call, the sign-in or the setup is over: nobody is told, the menu shows what the update waits for
        bool Postpone(string version)
        {
            if (!Occupied) return false;
            storage.Log("update_postponed", version);
            checkText = "Update to " + version + " waits for the end of the " + (view.Busy ? "call" : view.SigningIn ? "sign-in" : "setup");
            postponed = true;
            return true;
        }

        // Looked for at start and every 4 hours, installed by itself; never during a call or a sign-in, and by itself not
        // before the relay has said how it is, which the new version is then measured by. A version that did not work here is
        // installed again only from the menu.
        async Task CheckForUpdate(bool asked)
        {
            if (updating || exiting || probation != null) return;
            if (!asked && view.State == TrayState.Connecting && DateTime.UtcNow - opened < Probation.Longest) { updateTimer.Interval = 5000; return; }
            updating = true;
            string found = "";
            try
            {
                string work = Path.Combine(storage.Root, "Updates");
                Uri url = Updater.CheckUrl(update.Url);
                string target = Path.GetDirectoryName(InstallSupport.Exe);
                Updater.Clean(work);
                FileSwap.Clean(target);
                UpdateInfo info;
                using (var cancel = new CancellationTokenSource(TimeSpan.FromSeconds(30))) info = await Updater.Fetch(http, url, cancel.Token);
                if (!Updater.IsNewer(info, Updater.Current)) { checkText = CheckLabel + " (" + Updater.Current.ToString(3) + " is the latest, " + DateTime.Now.ToString("HH:mm") + ")"; return; }
                found = info.version;
                if (!asked && storage.LoadSettings().RefusedVersion == found) return;
                if (Postpone(found)) return;
                if (!Updater.CanWrite(target)) throw new UnauthorizedAccessException("The program folder cannot be written: " + target);
                storage.Log("update_started", found);
                checkText = "Updating to " + found + "...";
                string staged = await Updater.Prepare(http, url, info, work, CancellationToken.None);
                // a call can start during the download
                if (Postpone(found)) return;
                var plan = new UpdatePlan { Staged = staged, Target = target, WaitPid = Process.GetCurrentProcess().Id, DataRoot = storage.Root, Version = found, RestartArguments = update.RestartArguments, RelayWorked = view.State != TrayState.Failed };
                Process.Start(Updater.Launch(plan, work)).Dispose();
                storage.Log("update_restarting", found);
                Exit();
            }
            catch (Exception exception)
            {
                // the inner error names the proxy or certificate trouble, the outer one only says that the request failed
                storage.Log(found.Length > 0 ? "update_failed" : "update_check_failed", exception.GetBaseException().Message);
                checkText = found.Length > 0 ? "Update to " + found + " failed, try again" : CheckLabel + " (last check failed, " + DateTime.Now.ToString("HH:mm") + ")";
            }
            finally { updating = false; ShowCheck(); }
        }

        protected override void Dispose(bool disposing)
        {
            if (disposing)
            {
                SystemEvents.SessionEnding -= SessionEnding;
                timer.Dispose(); updateTimer.Dispose(); http.Dispose();
                icon.Visible = false;
                icon.Dispose();
            }
            base.Dispose(disposing);
        }
    }
}
