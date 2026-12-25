using System;
using System.Drawing;
using System.Threading;
using System.Threading.Tasks;
using System.Windows.Forms;

namespace TeamsRelayWindows
{
    // What the window starts from: a PC with a relay joined already keeps everything but the lines that change
    public sealed class SetupStart
    {
        public bool Joined, AtSignIn = true;
        public string Site = "", Account = "", Computer = "";
    }

    // What the window needs from the app; the tests give their own
    public sealed class SetupActions
    {
        public Func<JoinLines, CancellationToken, Task<string>> Check;
        // relay.env and the data folder written, sign-in or relay started; ends with an exception that says what failed
        public Func<SetupValues, Task> Apply;
        public Action SignIn;
        public Func<HostFacts> Facts;
        public Action<bool> StartAtSignIn;
        public Action<string> OpenSite;
        // out of the clipboard once it is in relay.env
        public Action<string> ForgetToken;
    }

    // "Set up...": joins this PC to the site and signs in to Teams. Three pages in one small window: the lines of the site,
    // the sign-in in a window of the browser, the end.
    public sealed class SetupWindow : Form
    {
        static readonly Color Ink = Color.FromArgb(0x1F, 0x1F, 0x24), Quiet = Color.FromArgb(0x5C, 0x5F, 0x6A), Trouble = Color.FromArgb(0xB4, 0x23, 0x18), Accent = Color.FromArgb(0x50, 0x46, 0xC8);
        const int Wide = 452;

        readonly SetupStart start;
        readonly SetupActions actions;
        readonly CancellationTokenSource closing = new CancellationTokenSource();
        readonly System.Windows.Forms.Timer timer = new System.Windows.Forms.Timer { Interval = 500 };
        readonly FlowLayoutPanel body, buttons;
        readonly Label heading, text, message;
        readonly LinkLabel site;
        readonly TextBox pasted, computer;
        readonly Label pastedLabel, computerLabel;
        readonly CheckBox atSignIn, otherAccount;
        readonly ProgressBar progress;
        readonly Button paste, next, close;
        JoinLines lines;
        Page page;
        bool working;

        public enum Page { Join, SignIn, Done }

        public Page Current { get { return page; } }
        public string Heading { get { return heading.Text; } }
        public string Words { get { return text.Text; } }
        public string Message { get { return message.Visible || message.Text.Length > 0 ? message.Text : ""; } }
        public string PasteField { get { return pasted.Text; } }
        public string ComputerName { get { return computer.Text; } set { computer.Text = value; } }
        public bool CanGoOn { get { return next.Enabled; } }
        public string NextLabel { get { return next.Text; } }
        public bool OtherAccount { get { return otherAccount.Checked; } set { otherAccount.Checked = value; } }

        public SetupWindow(SetupStart start, SetupActions actions, Icon icon)
        {
            this.start = start;
            this.actions = actions;
            Text = "Set up TeamsRelay";
            Icon = icon;
            Font = new Font("Segoe UI", 9.75f);
            AutoScaleMode = AutoScaleMode.Dpi;
            AutoScaleDimensions = new SizeF(96f, 96f);
            BackColor = Color.White;
            ForeColor = Ink;
            FormBorderStyle = FormBorderStyle.FixedDialog;
            MaximizeBox = false;
            StartPosition = FormStartPosition.CenterScreen;
            AutoSize = true;
            AutoSizeMode = AutoSizeMode.GrowAndShrink;

            heading = Line(new Label { Font = new Font("Segoe UI Semibold", 15f), AccessibleRole = AccessibleRole.StaticText }, 0, 8);
            text = Line(new Label { ForeColor = Ink }, 0, 4);
            site = Line(new LinkLabel { Text = "Open " + Host(Tray.Site), LinkColor = Accent, ActiveLinkColor = Accent, LinkBehavior = LinkBehavior.HoverUnderline }, 0, 14);
            site.LinkClicked += delegate { actions.OpenSite(Tray.Site); };
            pastedLabel = Line(new Label { Text = "&Lines from the site" }, 0, 4);
            // never typed in and never showing what was pasted: only what was understood, the token as dots
            pasted = new TextBox { Multiline = true, ReadOnly = true, ShortcutsEnabled = false, Width = Wide - 96, Height = 44, BackColor = Color.White, BorderStyle = BorderStyle.FixedSingle, Font = new Font("Consolas", 9f), AccessibleName = "Lines from the site", Margin = new Padding(0, 0, 8, 0) };
            paste = new Button { Text = "&Paste", Width = 88, Height = 44, Margin = new Padding(0), UseVisualStyleBackColor = true };
            paste.Click += delegate { PasteLines(); };
            var row = new FlowLayoutPanel { AutoSize = true, WrapContents = false, Margin = new Padding(0, 0, 0, 14) };
            row.Controls.Add(pasted); row.Controls.Add(paste);
            computerLabel = Line(new Label { Text = "&Name of this computer, as the site shows it" }, 0, 4);
            computer = new TextBox { Width = Wide, MaxLength = 100, Text = start.Computer, Margin = new Padding(0, 0, 0, 12), BorderStyle = BorderStyle.FixedSingle };
            atSignIn = new CheckBox { Text = "&Start TeamsRelay when I sign in to Windows", AutoSize = true, Checked = start.AtSignIn, Margin = new Padding(0, 0, 0, 6) };
            otherAccount = new CheckBox { Text = "Use &another Teams account on this PC", AutoSize = true, Margin = new Padding(0, 0, 0, 6) };
            otherAccount.CheckedChanged += delegate { Say(otherAccount.Checked ? "The current account signs out of TeamsRelay on this PC and its messages here are put aside. Give the new account an entry of its own on the site." : "", false); };
            progress = new ProgressBar { Style = ProgressBarStyle.Marquee, MarqueeAnimationSpeed = 30, Width = Wide, Height = 4, Margin = new Padding(0, 8, 0, 8) };
            message = Line(new Label { AccessibleRole = AccessibleRole.Alert }, 6, 0);

            body = new FlowLayoutPanel { FlowDirection = FlowDirection.TopDown, WrapContents = false, AutoSize = true, Padding = new Padding(24, 20, 24, 16), MinimumSize = new Size(Wide + 48, 0), Margin = new Padding(0) };
            body.Controls.AddRange(new Control[] { heading, text, site, pastedLabel, row, computerLabel, computer, atSignIn, otherAccount, progress, message });
            next = new Button { AutoSize = true, MinimumSize = new Size(104, 32), Margin = new Padding(8, 0, 0, 0), UseVisualStyleBackColor = true };
            next.Click += async delegate { await GoOn(); };
            close = new Button { AutoSize = true, MinimumSize = new Size(88, 32), Margin = new Padding(8, 0, 0, 0), UseVisualStyleBackColor = true, Text = "Cancel" };
            close.Click += delegate { Close(); };
            buttons = new FlowLayoutPanel { FlowDirection = FlowDirection.RightToLeft, AutoSize = true, Padding = new Padding(24, 12, 0, 14), Dock = DockStyle.Fill, BackColor = Color.FromArgb(0xF3, 0xF3, 0xF7), Margin = new Padding(0) };
            buttons.Controls.Add(close); buttons.Controls.Add(next);
            var whole = new TableLayoutPanel { ColumnCount = 1, AutoSize = true, AutoSizeMode = AutoSizeMode.GrowAndShrink, Margin = new Padding(0) };
            whole.Controls.Add(body, 0, 0); whole.Controls.Add(buttons, 0, 1);
            Controls.Add(whole);
            CancelButton = close;
            AcceptButton = next;
            timer.Tick += delegate { Look(); };
            ShowJoin();
        }

        static T Line<T>(T label, int above, int below) where T : Label
        {
            label.AutoSize = true;
            label.MaximumSize = new Size(Wide, 0);
            label.Margin = new Padding(0, above, 0, below);
            return label;
        }

        static string Host(string url) { return new Uri(url).Host; }

        void Say(string what, bool trouble)
        {
            message.Text = what;
            message.ForeColor = trouble ? Trouble : Quiet;
            message.Visible = what.Length > 0;
        }

        void Fill(Page shown, string title, string words, bool busy)
        {
            page = shown;
            heading.Text = title;
            text.Text = words;
            foreach (Control control in new Control[] { pastedLabel, pasted.Parent, computerLabel, computer, atSignIn }) control.Visible = shown == Page.Join;
            otherAccount.Visible = shown == Page.Join && start.Joined;
            site.Visible = shown != Page.SignIn;
            progress.Visible = busy;
        }

        void ShowJoin()
        {
            timer.Stop();
            string words = start.Joined
                ? "This PC is joined to " + Host(start.Site) + (start.Account.Length > 0 ? " with " + start.Account : "") + ". The lines you paste here replace that site and token; nothing else changes.\n\nOn the site: Settings, relay tokens of the Teams accounts, New token. Or Add from another computer, for a new entry."
                : "On the site, open the account menu, choose Add from another computer, press Copy and come back here.";
            Fill(Page.Join, start.Joined ? "Change the site of this PC" : "Join this PC to the site", words, false);
            next.Text = start.Joined ? "Replace" : "Connect";
            close.Text = "Cancel";
            next.Visible = true;
            next.Enabled = lines != null;
        }

        // The clipboard as a person fills it; the field shows only what was understood of it
        void PasteLines()
        {
            string copied;
            try { copied = Clipboard.GetText(); }
            catch (System.Runtime.InteropServices.ExternalException) { Say("The clipboard is in use by another program. Try again.", true); return; }
            Take(copied);
        }

        public void Take(string copied)
        {
            if (working || page != Page.Join) return;
            JoinLines read = JoinLines.Parse(copied);
            lines = read.Problem.Length == 0 ? read : null;
            pasted.Text = lines == null ? "" : "SERVER_URL=" + lines.Url + "\r\nSERVER_TOKEN=" + new string('\u2022', 24);
            next.Enabled = lines != null;
            Say(read.Problem, true);
            if (lines != null && next.CanFocus) next.Focus();
        }

        protected override bool ProcessCmdKey(ref System.Windows.Forms.Message sent, Keys keys)
        {
            // in the name of the computer Ctrl+V is an ordinary paste, unless it is the lines
            if ((keys == (Keys.Control | Keys.V) || keys == (Keys.Shift | Keys.Insert)) && page == Page.Join && (ActiveControl != computer || HasLines())) { PasteLines(); return true; }
            return base.ProcessCmdKey(ref sent, keys);
        }

        static bool HasLines()
        {
            try { return Clipboard.GetText().IndexOf("SERVER_TOKEN", StringComparison.OrdinalIgnoreCase) >= 0; }
            catch (System.Runtime.InteropServices.ExternalException) { return false; }
        }

        // The button on the right: join, sign in again, or the site at the end
        public async Task GoOn()
        {
            if (working) return;
            if (page == Page.Done) { actions.OpenSite(Tray.Site); Close(); return; }
            if (page == Page.SignIn) { ShowSignIn(true); actions.SignIn(); return; }
            if (lines == null) return;
            working = true;
            Enable(false);
            progress.Visible = true;
            Say("Asking " + lines.Host + " about the token...", false);
            string wrong;
            try
            {
                wrong = await actions.Check(lines, closing.Token);
                if (wrong.Length == 0)
                {
                    Say("Writing the settings of this PC...", false);
                    await actions.Apply(new SetupValues { Url = lines.Url, Token = lines.Token, Computer = computer.Text.Trim(), OtherAccount = otherAccount.Checked });
                    actions.ForgetToken(lines.Token);
                    actions.StartAtSignIn(atSignIn.Checked);
                }
            }
            catch (OperationCanceledException) { return; }
            catch (Exception exception) { wrong = exception.Message; }
            finally { working = false; }
            if (IsDisposed || closing.IsCancellationRequested) return;
            progress.Visible = false;
            Enable(true);
            if (wrong.Length > 0) { Say(wrong, true); return; }
            lines = null;
            pasted.Text = "";
            ShowSignIn(!start.Joined || otherAccount.Checked);
        }

        void Enable(bool on)
        {
            foreach (Control control in new Control[] { paste, computer, atSignIn, otherAccount, next }) control.Enabled = on;
        }

        void ShowSignIn(bool signIn)
        {
            Say("", false);
            if (!signIn) Fill(Page.SignIn, "Joining the site", "This PC goes on with the Teams account it has.", true);
            else Fill(Page.SignIn, "Sign in to Teams", "A browser window opens. Sign in with the account the site should show, and answer Yes to \"Stay signed in?\". The window closes by itself once Teams shows your chats.", true);
            next.Visible = false;
            close.Text = "Close";
            timer.Start();
        }

        // The sign-in and the first connection, as the app sees them
        void Look()
        {
            HostFacts facts = actions.Facts();
            RelayView view = RelayView.From(facts, DateTime.UtcNow);
            if (facts.Phase == HostPhase.Stopped || facts.Phase == HostPhase.NotSetUp) { next.Visible = false; progress.Visible = true; Say("Starting...", false); return; }
            if (facts.Phase == HostPhase.SigningIn) { Say("Waiting for the sign-in in that window...", false); return; }
            if (facts.SignInFailed || view.State == TrayState.SignIn)
            {
                Offer(facts.SignInFailed ? "The sign-in was not finished: the window was closed, or nobody signed in for 15 minutes." : "Teams asks to sign in.", "Sign in again");
                return;
            }
            if (view.State == TrayState.Connected && view.Reported)
            {
                timer.Stop();
                Say("", false);
                Fill(Page.Done, facts.Status.Account.Length > 0 ? "Connected as " + facts.Status.Account : "Connected", "This account shows on the site within a minute. TeamsRelay keeps running: its icon is near the clock, behind the arrow, and its menu has the sign-in and this setup.", false);
                next.Text = "Open the site";
                next.Visible = true;
                next.Enabled = true;
                close.Text = "Close";
                return;
            }
            next.Visible = false;
            progress.Visible = view.State == TrayState.Connecting;
            if (view.State == TrayState.Connecting) { Say("Signed in. Connecting to Teams, this can take a minute...", false); return; }
            Say(view.Detail.Length > 0 ? view.Title + ": " + view.Detail + ". TeamsRelay keeps trying; the log in its menu says more." : view.Title, true);
        }

        void Offer(string what, string button)
        {
            progress.Visible = false;
            Say(what, true);
            next.Text = button;
            next.Enabled = true;
            next.Visible = true;
        }

        protected override void OnFormClosed(FormClosedEventArgs e)
        {
            timer.Stop();
            closing.Cancel();
            lines = null;
            base.OnFormClosed(e);
        }

        protected override void Dispose(bool disposing)
        {
            if (disposing) timer.Dispose();
            base.Dispose(disposing);
        }
    }
}
