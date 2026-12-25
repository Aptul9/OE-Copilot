using System;

namespace TeamsRelayWindows
{
    public enum TrayState { Connected, Connecting, SignIn, Failed, Stopped }

    public enum HostPhase { Stopped, Unusable, Running, Waiting, SigningIn, OtherRelay }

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
    }

    // What the icon, the tooltip and the menu show
    public sealed class RelayView
    {
        public static readonly TimeSpan Silent = TimeSpan.FromMinutes(2);
        public const int FailuresShown = 3;

        public TrayState State;
        public string Title = "", Detail = "";
        public bool NeedsFolder, OtherRelay, SigningIn, Fallback;

        static RelayView Of(TrayState state, string title, string detail) { return new RelayView { State = state, Title = title, Detail = detail ?? "" }; }

        public static RelayView From(HostFacts facts, DateTime nowUtc)
        {
            RelayView view = Judge(facts, nowUtc);
            view.NeedsFolder = facts.Phase == HostPhase.Unusable;
            view.OtherRelay = facts.Phase == HostPhase.OtherRelay;
            view.SigningIn = facts.Phase == HostPhase.SigningIn;
            string engine = !string.IsNullOrEmpty(facts.EngineSetting) ? facts.EngineSetting : facts.Status != null ? facts.Status.Engine : "";
            view.Fallback = string.Equals(engine, EnvFile.EngineBrowser, StringComparison.OrdinalIgnoreCase);
            if (view.OtherRelay) view.Detail = "Run by another program (pid " + facts.OtherPid + ", pm2 for example), not by this app";
            if (facts.Notice.Length > 0) view.Detail = facts.Notice;
            return view;
        }

        static RelayView Judge(HostFacts facts, DateTime nowUtc)
        {
            switch (facts.Phase)
            {
                case HostPhase.Stopped: return Of(TrayState.Stopped, "Stopped", "");
                case HostPhase.Unusable: return Of(TrayState.Failed, "Relay cannot start", facts.Problem);
                case HostPhase.SigningIn: return Of(TrayState.SignIn, "Signing in", "Finish the sign-in in the browser window");
                case HostPhase.Waiting:
                    if (facts.Failures < FailuresShown) return Of(TrayState.Connecting, "Restarting", "The relay stopped (exit code " + facts.ExitCode + ")");
                    if (facts.Status != null && facts.Status.State == "failed" && facts.Status.At >= facts.StartedUtc && facts.Status.Detail.Length > 0) return Of(TrayState.Failed, "Relay keeps stopping", facts.Status.Detail);
                    return Of(TrayState.Failed, "Relay keeps stopping", "Exit code " + facts.ExitCode + ", see the log. Next try at " + facts.RetryUtc.ToLocalTime().ToString("HH:mm:ss"));
            }
            RelayStatus status = facts.Status;
            bool other = facts.Phase == HostPhase.OtherRelay;
            // a status older than this run belongs to the run before it
            bool own = status != null && (other || status.At >= facts.StartedUtc.AddSeconds(-1));
            if (!own || (nowUtc - status.At).Duration() > Silent)
            {
                if (other) return Of(TrayState.Stopped, "Another relay is running", "");
                if (nowUtc < facts.GraceUntilUtc) return Of(TrayState.Connecting, "Connecting", "");
                if (own) return Of(TrayState.Failed, "Relay is not answering", "Last sign of life at " + status.At.ToLocalTime().ToString("HH:mm:ss"));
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

    // One balloon when a sign-in becomes needed or the relay fails; the same trouble is told again only after a connection
    public sealed class BalloonGate
    {
        TrayState? told;

        public bool Needed(RelayView view)
        {
            if (view.State == TrayState.Connected) { told = null; return false; }
            if (view.State != TrayState.SignIn && view.State != TrayState.Failed) return false;
            if (view.SigningIn) { told = TrayState.SignIn; return false; }
            if (told == view.State) return false;
            told = view.State;
            return true;
        }
    }
}
