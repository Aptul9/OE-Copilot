using System;

namespace TeamsRelayWindows
{
    public enum TrayState { Connected, Connecting, SignIn, Failed, Stopped }

    public enum HostPhase { Stopped, NotSetUp, Unusable, Running, Waiting, SigningIn, OtherRelay }

    // What the supervisor knows, taken at one moment
    public sealed class HostFacts
    {
        public HostPhase Phase;
        public string Problem = "";
        // outcome of an action from the menu that did not work, shown until the next action
        public string Notice = "";
        public int Failures, ExitCode, OtherPid;
        public DateTime StartedUtc, RetryUtc;
        // after a resume from sleep the last heartbeat is old while the relay is well: no verdict before this time
        public DateTime GraceUntilUtc;
        public RelayStatus Status;
        public string EngineSetting;
        // the last sign-in ended without an account
        public bool SignInFailed;
    }

    // What the icon, the tooltip and the menu show
    public sealed class RelayView
    {
        public static readonly TimeSpan Silent = TimeSpan.FromMinutes(2);
        public const int FailuresShown = 3;

        public TrayState State;
        public string Title = "", Detail = "", Mail = "";
        // the mail alone asks for a sign-in: the icon says so, the state stays the one of Teams
        public bool MailSignIn;
        public TrayState Icon { get { return MailSignIn && State != TrayState.Failed ? TrayState.SignIn : State; } }
        public bool NotSetUp, Unusable, OtherRelay, SigningIn, Fallback, Busy;
        // the relay itself said so, in a status of this run; it ended several times in a row
        public bool Reported, KeepsStopping;

        static RelayView Of(TrayState state, string title, string detail) { return new RelayView { State = state, Title = title, Detail = detail ?? "" }; }

        public static RelayView From(HostFacts facts, DateTime nowUtc)
        {
            RelayView view = Judge(facts, nowUtc);
            view.NotSetUp = facts.Phase == HostPhase.NotSetUp;
            view.Unusable = facts.Phase == HostPhase.Unusable;
            view.OtherRelay = facts.Phase == HostPhase.OtherRelay;
            view.SigningIn = facts.Phase == HostPhase.SigningIn;
            view.KeepsStopping = facts.Phase == HostPhase.Waiting && facts.Failures >= FailuresShown;
            view.Reported = Fresh(facts, nowUtc);
            view.Busy = view.Reported && facts.Status.Busy;
            view.Mail = view.Reported ? MailLine(facts.Status.Mail) : "";
            view.MailSignIn = view.Reported && facts.Status.Mail == "signin";
            string engine = !string.IsNullOrEmpty(facts.EngineSetting) ? facts.EngineSetting : facts.Status != null ? facts.Status.Engine : "";
            view.Fallback = string.Equals(engine, EnvFile.EngineBrowser, StringComparison.OrdinalIgnoreCase);
            if (view.OtherRelay) view.Detail = "Run by another program (pid " + facts.OtherPid + ", pm2 for example), not by this app";
            if (facts.Notice.Length > 0) view.Detail = facts.Notice;
            return view;
        }

        static string MailLine(string mail)
        {
            switch (mail)
            {
                case "ok": return "Mail: connected";
                case "off": return "Mail: off";
                case "signin": return "Mail: sign in needed";
                case "failed": return "Mail: not working";
                default: return "";
            }
        }

        // a status older than this run belongs to the run before it
        static bool Own(HostFacts facts) { return facts.Status != null && (facts.Phase == HostPhase.OtherRelay || facts.Phase == HostPhase.Running && facts.Status.At >= facts.StartedUtc.AddSeconds(-1)); }

        static bool Fresh(HostFacts facts, DateTime nowUtc) { return Own(facts) && (nowUtc - facts.Status.At).Duration() <= Silent; }

        static RelayView Judge(HostFacts facts, DateTime nowUtc)
        {
            switch (facts.Phase)
            {
                case HostPhase.Stopped: return Of(TrayState.Stopped, "Stopped", "");
                case HostPhase.NotSetUp: return Of(TrayState.Stopped, "Not set up yet", "Choose Set up... from this menu");
                case HostPhase.Unusable: return Of(TrayState.Failed, "Relay cannot start", facts.Problem);
                case HostPhase.SigningIn: return Of(TrayState.SignIn, "Signing in", "Finish the sign-in in the browser window");
                case HostPhase.Waiting:
                    if (facts.Failures < FailuresShown) return Of(TrayState.Connecting, "Restarting", "The relay stopped (exit code " + facts.ExitCode + ")");
                    if (facts.Status != null && facts.Status.State == "failed" && facts.Status.At >= facts.StartedUtc && facts.Status.Detail.Length > 0) return Of(TrayState.Failed, "Relay keeps stopping", facts.Status.Detail);
                    return Of(TrayState.Failed, "Relay keeps stopping", "Exit code " + facts.ExitCode + ", see the log. Next try at " + facts.RetryUtc.ToLocalTime().ToString("HH:mm:ss"));
            }
            RelayStatus status = facts.Status;
            bool other = facts.Phase == HostPhase.OtherRelay;
            if (!Fresh(facts, nowUtc))
            {
                if (other) return Of(TrayState.Stopped, "Another relay is running", "");
                if (nowUtc < facts.GraceUntilUtc) return Of(TrayState.Connecting, "Connecting", "");
                if (Own(facts)) return Of(TrayState.Failed, "Relay is not answering", "Last sign of life at " + status.At.ToLocalTime().ToString("HH:mm:ss"));
                if (nowUtc - facts.StartedUtc <= Silent) return Of(TrayState.Connecting, "Starting", "");
                return Of(TrayState.Failed, "Relay is not answering", "It runs but has written no status.json");
            }
            string account = status.Account.Length > 0 ? ": " + status.Account : "";
            switch (status.State)
            {
                case "connected": return Of(TrayState.Connected, "Connected" + account, status.Detail);
                case "connecting": return Of(TrayState.Connecting, "Connecting" + account, status.Detail);
                case "signin": return Of(TrayState.SignIn, "Sign-in needed" + account, status.Detail);
                case "offline": return Of(TrayState.Stopped, "Offline" + account, status.Detail);
                case "failed": return Of(TrayState.Failed, "Failed" + account, status.Detail);
                default: return Of(TrayState.Failed, "Unknown relay state" + account, status.State);
            }
        }
    }

    public enum Verdict { Wait, Good, Bad }

    // The first minutes of a new version: good once its relay works as far as this PC lets it, bad when the relay keeps
    // stopping, reports a failure that lasts, or reports nothing
    public sealed class Probation
    {
        public static readonly TimeSpan Failing = TimeSpan.FromSeconds(30), Longest = TimeSpan.FromMinutes(5);
        readonly DateTime started;
        DateTime? failing;

        public Probation(DateTime startedUtc) { started = startedUtc; }

        public Verdict Judge(RelayView view, DateTime nowUtc)
        {
            if (view.NotSetUp || view.OtherRelay || view.SigningIn || view.Reported && (view.State == TrayState.Connected || view.State == TrayState.SignIn || view.State == TrayState.Stopped)) return Verdict.Good;
            if (view.KeepsStopping || view.Unusable || nowUtc - started > Longest) return Verdict.Bad;
            if (view.State != TrayState.Failed) { failing = null; return Verdict.Wait; }
            if (failing == null) failing = nowUtc;
            return nowUtc - failing.Value >= Failing ? Verdict.Bad : Verdict.Wait;
        }
    }

    // One balloon when a sign-in becomes needed or the relay fails; the same trouble is told again only after a connection
    public sealed class BalloonGate
    {
        TrayState? told;

        public bool Needed(RelayView view)
        {
            if (view.Icon == TrayState.Connected) { told = null; return false; }
            if (view.Icon != TrayState.SignIn && view.Icon != TrayState.Failed) return false;
            if (view.SigningIn) { told = TrayState.SignIn; return false; }
            if (told == view.Icon) return false;
            told = view.Icon;
            return true;
        }
    }
}
