using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Text;
using System.Threading;

namespace TeamsRelayWindows
{
    // Runs the relay and keeps it running. One thread owns the processes and takes the actions of the menu one at a time;
    // the tray only reads Facts.
    public sealed class RelayHost
    {
        static readonly TimeSpan StepEvery = TimeSpan.FromSeconds(1);
        // app/src/local/stop.ts gives itself 10 seconds, pm2 gave it 15
        static readonly TimeSpan StopWait = TimeSpan.FromSeconds(15);
        static readonly TimeSpan Steady = TimeSpan.FromSeconds(60);
        static readonly TimeSpan LockCheck = TimeSpan.FromSeconds(5);
        // pm2 restarts its relay within seconds: the state folder is free only after this long without a holder
        static readonly TimeSpan LockFree = TimeSpan.FromSeconds(60);
        static readonly TimeSpan SleepGap = TimeSpan.FromSeconds(30);
        static readonly TimeSpan ResumeGrace = TimeSpan.FromSeconds(90);

        readonly Storage storage;
        readonly RelayPackage package;
        readonly Queue<Action> actions = new Queue<Action>();
        readonly AutoResetEvent wake = new AutoResetEvent(false);
        readonly ManualResetEvent ended = new ManualResetEvent(false);
        readonly Thread thread;
        volatile HostFacts facts = new HostFacts { Phase = HostPhase.Stopped };
        volatile bool ending;

        OwnedProcess relay, login;
        HostPhase phase = HostPhase.Stopped;
        string folder = "", problem = "", notice = "", stateDir = "", engine = "";
        int failures, exitCode, otherPid;
        DateTime started, retry, grace, setupAgain, lastStep = DateTime.UtcNow, otherSeen;
        RelayStatus status;

        public HostFacts Facts { get { return facts; } }
        public WaitHandle Ended { get { return ended; } }

        public RelayHost(Storage storage, RelayPackage package)
        {
            this.storage = storage;
            this.package = package;
            thread = new Thread(Run) { IsBackground = true, Name = "relay" };
        }

        public void Start() { thread.Start(); }
        public void Restart() { Post(delegate { StopAll(); StartNow(); }); }
        public void SignIn() { Post(BeginSignIn); }
        public void UseFallback(bool on) { Post(delegate { SetEngine(on ? EnvFile.EngineBrowser : EnvFile.EngineRust); }); }
        public void End() { ending = true; wake.Set(); }

        // 2, 4, 8 ... seconds, at most 5 minutes
        public static TimeSpan Backoff(int failures) { return TimeSpan.FromSeconds(Math.Min(300, Math.Pow(2, Math.Max(1, Math.Min(failures, 10))))); }

        void Post(Action action) { lock (actions) actions.Enqueue(action); wake.Set(); }

        void Run()
        {
            string reported = "";
            Load();
            while (!ending)
            {
                try
                {
                    Action action = null;
                    lock (actions) if (actions.Count > 0) action = actions.Dequeue();
                    if (action != null) { notice = ""; Load(); action(); Load(); }
                    Step();
                }
                catch (Exception exception)
                {
                    if (reported != exception.Message) storage.Log("supervisor_error", exception.Message);
                    reported = exception.Message;
                    notice = exception.Message;
                }
                Publish();
                bool more;
                lock (actions) more = actions.Count > 0;
                if (!more && !ending) wake.WaitOne(StepEvery);
            }
            try { StopAll(); }
            catch (Exception exception) { storage.Log("stop_failed", exception.Message); }
            Dispose(ref relay);
            Dispose(ref login);
            ended.Set();
        }

        static void Dispose(ref OwnedProcess process)
        {
            if (process != null) process.Dispose();
            process = null;
        }

        void StopAll()
        {
            foreach (OwnedProcess process in new[] { login, relay })
            {
                if (process == null) continue;
                bool clean = process.Stop(StopWait);
                storage.Log(process == relay ? "relay_stopped" : "sign_in_stopped", clean ? "" : "ended by force after " + StopWait.TotalSeconds + " s");
            }
            login = null;
            relay = null;
            phase = HostPhase.Stopped;
            Publish();
        }

        void StartNow() { failures = 0; retry = DateTime.MinValue; otherSeen = DateTime.MinValue; }

        // settings.json and the engine change through the menu, or by hand before a restart
        void Load()
        {
            folder = storage.DataFolder(storage.LoadSettings());
            engine = EnvFile.Read(DataFolder.EnvPath(folder), EnvFile.EngineKey) ?? "";
        }

        void Publish()
        {
            facts = new HostFacts
            {
                Phase = phase, Problem = problem, Notice = notice, Failures = failures, ExitCode = exitCode, OtherPid = otherPid,
                StartedUtc = started, RetryUtc = retry, GraceUntilUtc = grace, Status = status,
                EngineSetting = engine
            };
        }

        void Step()
        {
            DateTime now = DateTime.UtcNow;
            if (now - lastStep > SleepGap) grace = now + ResumeGrace;
            lastStep = now;
            if (login != null)
            {
                if (!login.Process.HasExited) return;
                storage.Log("sign_in_ended", "code=" + login.Process.ExitCode);
                if (login.Process.ExitCode != 0) notice = "The sign-in was not completed, see the log";
                Dispose(ref login);
                StartNow();
            }
            if (stateDir.Length > 0) status = RelayStatus.Read(stateDir) ?? status;
            if (relay != null)
            {
                if (!relay.Process.HasExited)
                {
                    if (failures > 0 && now - started > Steady) failures = 0;
                    return;
                }
                exitCode = relay.Process.ExitCode;
                Dispose(ref relay);
                failures++;
                retry = now + Backoff(failures);
                phase = HostPhase.Waiting;
                storage.Log("relay_exited", "code=" + exitCode + " after=" + (int)(now - started).TotalSeconds + "s next_in=" + Backoff(failures).TotalSeconds + "s");
            }
            problem = package.Problem();
            if (problem.Length == 0) problem = Prepare();
            if (problem.Length > 0) { phase = HostPhase.Unusable; return; }
            if (now < retry) return;
            int holder = RelayLock.Holder(stateDir, now, RelayLock.Alive);
            if (holder != 0)
            {
                if (otherPid != holder || phase != HostPhase.OtherRelay) storage.Log("other_relay", "pid=" + holder + " holds " + Path.Combine(stateDir, "relay.lock"));
                otherPid = holder;
                otherSeen = now;
                retry = now + LockCheck;
                failures = 0;
                phase = HostPhase.OtherRelay;
                return;
            }
            if (now - otherSeen < LockFree) return;
            // its own process holds the lock, and with it the state folder, from here on
            relay = Launch(package.Script, "", storage.Output.Write);
            started = now;
            phase = HostPhase.Running;
            storage.Log("relay_started", "pid=" + relay.Process.Id);
        }

        // The data folder ready for a start, or what is wrong with it. The folder of this app is made here, and a folder
        // without push keys and API token gets them from the relay's own setup script, which prints the token: not logged.
        string Prepare()
        {
            if (folder == storage.DefaultDataFolder && !File.Exists(DataFolder.EnvPath(folder)))
            {
                Directory.CreateDirectory(folder);
                File.Copy(package.EnvExample, DataFolder.EnvPath(folder));
                storage.Log("data_folder_made", folder);
            }
            string wrong = DataFolder.Problem(folder);
            if (wrong.Length > 0) return wrong;
            stateDir = DataFolder.StateDir(folder, Environment.GetEnvironmentVariable);
            if (File.Exists(Path.Combine(stateDir, "token"))) return "";
            string failed = "The data folder could not be set up: " + folder;
            if (DateTime.UtcNow < setupAgain) return failed;
            setupAgain = DateTime.UtcNow.AddMinutes(1);
            using (OwnedProcess setup = Launch(package.SetupScript, "", delegate { }))
            {
                if (!setup.Process.WaitForExit(60000) || setup.Process.ExitCode != 0) return failed;
                storage.Log("data_folder_set_up", folder);
            }
            return "";
        }

        void BeginSignIn()
        {
            if (login != null) return;
            if (package.Problem().Length > 0 || Prepare().Length > 0) return;
            StopAll();
            // what "npm run relay:login" runs (app/package.json)
            login = Launch(package.Script, " login", storage.Output.Write);
            phase = HostPhase.SigningIn;
            storage.Log("sign_in_started", "pid=" + login.Process.Id);
        }

        void SetEngine(string value)
        {
            if (DataFolder.Problem(folder).Length > 0) return;
            StopAll();
            StartNow();
            EnvFile.Set(DataFolder.EnvPath(folder), EnvFile.EngineKey, value);
            storage.Log("engine_set", value);
        }

        OwnedProcess Launch(string script, string arguments, Action<string> output)
        {
            // Windows certificate store: on a network that inspects HTTPS the root of its proxy is there, not in Node's own list
            var start = new ProcessStartInfo { FileName = package.Node, Arguments = "--use-system-ca \"" + script + "\"" + arguments, WorkingDirectory = folder, UseShellExecute = false, CreateNoWindow = true, RedirectStandardOutput = true, RedirectStandardError = true, StandardOutputEncoding = Encoding.UTF8, StandardErrorEncoding = Encoding.UTF8 };
            start.EnvironmentVariables["NODE_USE_SYSTEM_CA"] = "1";
            // the sign-in alert names the icon, not a command
            start.EnvironmentVariables["RELAY_TRAY"] = "1";
            // the process environment wins over relay.env: the engine is the one the menu wrote there, its executables are
            // the ones of this version
            start.EnvironmentVariables[RelayPackage.EngineDirKey] = package.EngineDir;
            start.EnvironmentVariables.Remove(EnvFile.EngineKey);
            return new OwnedProcess(start, output);
        }
    }
}
