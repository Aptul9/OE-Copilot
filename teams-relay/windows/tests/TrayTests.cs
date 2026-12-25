using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Net;
using System.Net.Http;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Web.Script.Serialization;
using TeamsRelayWindows;

public static class TrayTests
{
    static int count;
    static readonly DateTime Now = new DateTime(2026, 12, 25, 9, 0, 0, DateTimeKind.Utc);

    static void Check(string name, Action test)
    {
        try { test(); count++; }
        catch (Exception exception) { Console.Error.WriteLine(name + ": " + exception.Message); Environment.Exit(1); }
    }
    static void Equal<T>(T expected, T actual)
    {
        if (!object.Equals(expected, actual)) throw new Exception("Expected " + expected + "; got " + actual);
    }
    static void Throws(Action action)
    {
        try { action(); }
        catch (Exception) { return; }
        throw new Exception("Expected an exception");
    }
    static void InFolder(Action<string> test)
    {
        string root = Path.Combine(Path.GetTempPath(), "teamsrelay-tests-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(root);
        try { test(root); }
        finally { Directory.Delete(root, true); }
    }
    static byte[] Latin(string text) { return Encoding.GetEncoding(28591).GetBytes(text); }
    static string Latin(byte[] bytes) { return Encoding.GetEncoding(28591).GetString(bytes); }

    static RelayStatus Status(string state, int secondsAgo)
    {
        return new RelayStatus { State = state, Account = "a@b.it", Engine = "rust", At = Now.AddSeconds(-secondsAgo) };
    }
    static HostFacts Running(RelayStatus status, int startedSecondsAgo)
    {
        return new HostFacts { Phase = HostPhase.Running, StartedUtc = Now.AddSeconds(-startedSecondsAgo), Status = status };
    }
    static void State(TrayState expected, HostFacts facts) { Equal(expected, RelayView.From(facts, Now).State); }

    // A package as tools/package.ps1 makes it, around this build's own executable
    static string Package(string root, string commit)
    {
        if (Directory.Exists(Path.Combine(root, "package"))) Directory.Delete(Path.Combine(root, "package"), true);
        string staged = Path.Combine(root, "package");
        Directory.CreateDirectory(Path.Combine(staged, "relay", "dist"));
        File.Copy(typeof(Updater).Assembly.Location, Path.Combine(staged, Updater.ExecutableName));
        foreach (string name in new[] { "README.txt", "relay/node.exe", "relay/dist/relay.cjs" }) File.WriteAllText(Path.Combine(staged, name), "x");
        var files = new List<object>();
        foreach (string name in new[] { Updater.ExecutableName, "README.txt", "relay/node.exe", "relay/dist/relay.cjs" })
            files.Add(new Dictionary<string, object> { { "path", name }, { "bytes", new FileInfo(Path.Combine(staged, name)).Length }, { "sha256", Updater.Sha256(Path.Combine(staged, name)) } });
        File.WriteAllText(Path.Combine(staged, "package-manifest.json"), new JavaScriptSerializer().Serialize(new Dictionary<string, object> { { "version", Updater.Current.ToString(3) }, { "commit", commit }, { "files", files } }));
        return staged;
    }

    sealed class Served : HttpMessageHandler
    {
        public byte[] Body;
        protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancel)
        {
            return Task.FromResult(new HttpResponseMessage(HttpStatusCode.OK) { Content = new ByteArrayContent(Body) });
        }
    }

    public static int Main()
    {
        Check("status is read", delegate {
            RelayStatus status = RelayStatus.Parse("{\"v\":1,\"state\":\"connected\",\"detail\":\"d\",\"account\":\"a@b.it\",\"engine\":\"rust\",\"pid\":4,\"build\":\"x\",\"at\":\"2026-12-25T09:00:00.000Z\",\"lastSync\":null,\"tokenUntil\":null}");
            Equal("connected", status.State); Equal("d", status.Detail); Equal("a@b.it", status.Account); Equal("rust", status.Engine); Equal(Now, status.At);
            Equal(Now, RelayStatus.Parse("{\"v\":1,\"at\":\"2026-12-25T10:00:00+01:00\"}").At);
        });
        Check("status that cannot be trusted is refused", delegate {
            Throws(delegate { RelayStatus.Parse(""); });
            Throws(delegate { RelayStatus.Parse("[]"); });
            Throws(delegate { RelayStatus.Parse("{\"v\":1,\"state\":\"conn"); });
            Throws(delegate { RelayStatus.Parse("{\"v\":2,\"state\":\"connected\",\"at\":\"2026-12-25T09:00:00Z\"}"); });
            Throws(delegate { RelayStatus.Parse("{\"v\":1,\"state\":\"connected\"}"); });
        });
        Check("half written or absent status reads as none", delegate {
            InFolder(root => {
                Equal(null, RelayStatus.Read(root));
                File.WriteAllText(Path.Combine(root, "status.json"), "{\"v\":1,\"sta");
                Equal(null, RelayStatus.Read(root));
            });
        });
        Check("each relay state has its icon", delegate {
            State(TrayState.Connected, Running(Status("connected", 5), 60));
            State(TrayState.Connecting, Running(Status("connecting", 5), 60));
            State(TrayState.SignIn, Running(Status("signin", 5), 60));
            State(TrayState.Stopped, Running(Status("offline", 5), 60));
            State(TrayState.Failed, Running(Status("failed", 5), 60));
            State(TrayState.Failed, Running(Status("dancing", 5), 60));
            Equal("Connected: a@b.it", RelayView.From(Running(Status("connected", 5), 60), Now).Title);
        });
        Check("heartbeat older than two minutes is a failure", delegate {
            State(TrayState.Connected, Running(Status("connected", 119), 600));
            State(TrayState.Failed, Running(Status("connected", 121), 600));
            State(TrayState.Failed, Running(Status("connected", -121), 600));
        });
        Check("a resume from sleep gives the relay time to answer", delegate {
            HostFacts facts = Running(Status("connected", 3600), 7200);
            facts.GraceUntilUtc = Now.AddSeconds(30);
            State(TrayState.Connecting, facts);
        });
        Check("a status of the run before is not this one's", delegate {
            State(TrayState.Connecting, Running(Status("connected", 60), 30));
            State(TrayState.Connecting, Running(null, 100));
            State(TrayState.Failed, Running(null, 130));
        });
        Check("a relay that keeps stopping fails at the third time", delegate {
            var facts = new HostFacts { Phase = HostPhase.Waiting, Failures = 2, ExitCode = 1, StartedUtc = Now.AddSeconds(-10), RetryUtc = Now };
            State(TrayState.Connecting, facts);
            facts.Failures = 3;
            State(TrayState.Failed, facts);
            facts.Status = Status("failed", 5); facts.Status.Detail = "no token";
            Equal("no token", RelayView.From(facts, Now).Detail);
        });
        Check("a relay run by another program is said", delegate {
            var facts = new HostFacts { Phase = HostPhase.OtherRelay, OtherPid = 77, Status = Status("connected", 5) };
            RelayView view = RelayView.From(facts, Now);
            Equal(TrayState.Connected, view.State); Equal(true, view.OtherRelay); Equal(true, view.Detail.Contains("pid 77"));
            facts.Status = null;
            Equal("Another relay is running", RelayView.From(facts, Now).Title);
        });
        Check("the fallback mark follows relay.env, then the relay", delegate {
            HostFacts facts = Running(Status("connected", 5), 60);
            Equal(false, RelayView.From(facts, Now).Fallback);
            facts.Status.Engine = "browser";
            Equal(true, RelayView.From(facts, Now).Fallback);
            facts.EngineSetting = "rust";
            Equal(false, RelayView.From(facts, Now).Fallback);
        });
        Check("one balloon for each trouble", delegate {
            var gate = new BalloonGate();
            Func<TrayState, bool> told = state => gate.Needed(new RelayView { State = state });
            Equal(false, told(TrayState.Connecting));
            Equal(true, told(TrayState.SignIn)); Equal(false, told(TrayState.SignIn));
            Equal(false, told(TrayState.Connecting)); Equal(false, told(TrayState.SignIn));
            Equal(true, told(TrayState.Failed)); Equal(false, told(TrayState.Failed));
            Equal(false, told(TrayState.Connected)); Equal(true, told(TrayState.Failed));
            Equal(false, told(TrayState.Stopped));
            Equal(false, new BalloonGate().Needed(new RelayView { State = TrayState.SignIn, SigningIn = true }));
        });
        Check("only the engine line of relay.env changes", delegate {
            string before = "\u00EF\u00BB\u00BF# RELAY_ENGINE=no\r\nSERVER_TOKEN=caff\u00C3\u00A8 = #x\r\nRELAY_ENGINE=rust\r\n\r\nLAST=1";
            Equal(before.Replace("\r\nRELAY_ENGINE=rust", "\r\nRELAY_ENGINE=browser"), Latin(EnvFile.With(Latin(before), EnvFile.EngineKey, "browser")));
            Equal("A=1\nRELAY_ENGINE=rust\n", Latin(EnvFile.With(Latin("A=1"), EnvFile.EngineKey, "rust")));
            Equal("A=1\r\nRELAY_ENGINE=rust\r\n", Latin(EnvFile.With(Latin("A=1\r\n"), EnvFile.EngineKey, "rust")));
            Equal("RELAY_ENGINE=rust\n", Latin(EnvFile.With(new byte[0], EnvFile.EngineKey, "rust")));
            Equal("RELAY_ENGINE_X=1\nRELAY_ENGINE=rust\n", Latin(EnvFile.With(Latin("RELAY_ENGINE_X=1\n"), EnvFile.EngineKey, "rust")));
            Equal("export RELAY_ENGINE=b\nRELAY_ENGINE=b", Latin(EnvFile.With(Latin("export RELAY_ENGINE=x\nRELAY_ENGINE=y"), EnvFile.EngineKey, "b")));
        });
        Check("relay.env on disk", delegate {
            InFolder(root => {
                string path = Path.Combine(root, "relay.env");
                EnvFile.Set(path, EnvFile.EngineKey, "browser");
                Equal("browser", EnvFile.Read(path, EnvFile.EngineKey));
                EnvFile.Set(path, EnvFile.EngineKey, "rust");
                Equal("RELAY_ENGINE=rust\n", File.ReadAllText(path));
                Equal(1, Directory.GetFiles(root).Length);
                File.SetAttributes(path, FileAttributes.ReadOnly);
                try { Throws(delegate { EnvFile.Set(path, EnvFile.EngineKey, "browser"); }); }
                finally { File.SetAttributes(path, FileAttributes.Normal); }
                Equal("RELAY_ENGINE=rust\n", File.ReadAllText(path));
                Equal(1, Directory.GetFiles(root).Length);
            });
        });
        Check("values are read as Node reads them", delegate {
            Equal("state", EnvFile.Parse(Latin("STATE_DIR=state # here"), "STATE_DIR"));
            Equal("C:\\a b#c", EnvFile.Parse(Latin("STATE_DIR=\"C:\\a b#c\" # x\r\n"), "STATE_DIR"));
            Equal("2", EnvFile.Parse(Latin("A=1\nA=2\n"), "A"));
            Equal(null, EnvFile.Parse(Latin("#A=1\n"), "A"));
        });
        Check("state folder follows the rule of the relay", delegate {
            InFolder(root => {
                var environment = new Dictionary<string, string>();
                Func<string, string> get = key => environment.ContainsKey(key) ? environment[key] : null;
                Equal(Path.Combine(root, "state"), DataFolder.StateDir(root, get));
                File.WriteAllText(Path.Combine(root, "relay.env"), "INSTANCE=2\nSTATE_DIR=\n");
                Equal(Path.Combine(root, "state-2"), DataFolder.StateDir(root, get));
                File.WriteAllText(Path.Combine(root, "relay.env"), "INSTANCE=2\nSTATE_DIR=D:\\relay\n");
                Equal("D:\\relay", DataFolder.StateDir(root, get));
                environment["STATE_DIR"] = "mine";
                Equal(Path.Combine(root, "mine"), DataFolder.StateDir(root, get));
            });
        });
        Check("the lock of a running relay is seen", delegate {
            InFolder(root => {
                string path = Path.Combine(root, "relay.lock");
                Func<int, bool> alive = pid => pid == 42;
                Equal(0, RelayLock.Holder(root, DateTime.UtcNow, alive));
                File.WriteAllText(path, "{\"pid\":42,\"mode\":\"relay\",\"since\":\"x\"}");
                Equal(42, RelayLock.Holder(root, DateTime.UtcNow, alive));
                Equal(0, RelayLock.Holder(root, DateTime.UtcNow.AddMinutes(3), alive));
                Equal(0, RelayLock.Holder(root, DateTime.UtcNow, pid => false));
                File.WriteAllText(path, "{\"pid\":42,\"mode\":\"login\",\"since\":\"x\"}");
                Equal(0, RelayLock.Holder(root, DateTime.UtcNow, alive));
                File.WriteAllText(path, "");
                Equal(0, RelayLock.Holder(root, DateTime.UtcNow, alive));
            });
        });
        Check("what the folders lack is said", delegate {
            InFolder(root => {
                Equal(true, DataFolder.Problem(Path.Combine(root, "none")).Contains("not found"));
                Equal(true, DataFolder.Problem(root).Contains("relay.env"));
                File.WriteAllText(Path.Combine(root, "relay.env"), "");
                Equal("", DataFolder.Problem(root));
                var package = new RelayPackage(root);
                Equal(true, package.Problem().Contains("node.exe"));
                Directory.CreateDirectory(package.EngineDir);
                File.WriteAllText(package.Node, "");
                Equal(true, package.Problem().Contains("relay.cjs"));
                File.WriteAllText(package.Script, "");
                Equal("", package.Problem());
            });
        });
        Check("an update waits for the end of a call", delegate {
            RelayStatus status = RelayStatus.Parse("{\"v\":1,\"state\":\"connected\",\"busy\":true,\"at\":\"2026-12-25T09:00:00Z\"}");
            Equal(true, status.Busy);
            Equal(false, RelayStatus.Parse("{\"v\":1,\"state\":\"connected\",\"busy\":\"true\",\"at\":\"2026-12-25T09:00:00Z\"}").Busy);
            Equal(true, RelayView.From(Running(status, 60), Now).Busy);
            // the word of a relay that no longer answers, or of the run before, holds nothing up
            Equal(false, RelayView.From(Running(status, 600), Now.AddMinutes(3)).Busy);
            Equal(false, RelayView.From(Running(status, -5), Now).Busy);
        });
        Check("a new version stays only with a relay that works", delegate {
            Func<HostFacts, int, Verdict> judge = (facts, seconds) => new Probation(Now.AddSeconds(-seconds)).Judge(RelayView.From(facts, Now), Now);
            Equal(Verdict.Good, judge(Running(Status("connected", 5), 60), 60));
            Equal(Verdict.Good, judge(Running(Status("signin", 5), 60), 60));
            Equal(Verdict.Good, judge(Running(Status("offline", 5), 60), 60));
            Equal(Verdict.Good, judge(new HostFacts { Phase = HostPhase.OtherRelay, OtherPid = 7 }, 5));
            Equal(Verdict.Wait, judge(new HostFacts { Phase = HostPhase.Stopped }, 1));
            Equal(Verdict.Wait, judge(Running(null, 60), 60));
            Equal(Verdict.Wait, judge(Running(Status("connecting", 5), 200), 200));
            Equal(Verdict.Bad, judge(Running(Status("connecting", 5), 301), 301));
            Equal(Verdict.Bad, judge(new HostFacts { Phase = HostPhase.Waiting, Failures = 3 }, 10));
            Equal(Verdict.Wait, judge(new HostFacts { Phase = HostPhase.Waiting, Failures = 2 }, 10));
            Equal(Verdict.Bad, judge(new HostFacts { Phase = HostPhase.Unusable, Problem = "x" }, 1));
            var lasting = new Probation(Now);
            RelayView failed = RelayView.From(Running(Status("failed", 5), 60), Now);
            Equal(Verdict.Wait, lasting.Judge(failed, Now)); Equal(Verdict.Wait, lasting.Judge(failed, Now.AddSeconds(29))); Equal(Verdict.Bad, lasting.Judge(failed, Now.AddSeconds(30)));
        });
        Check("program files and relay change and go back together", delegate {
            InFolder(root => {
                string target = Path.Combine(root, "app"), staged = Path.Combine(root, "staged");
                Func<string> content = () => string.Join(";", Directory.GetFiles(target, "*", SearchOption.AllDirectories).OrderBy(file => file, StringComparer.Ordinal).Select(file => file.Substring(target.Length + 1) + "=" + File.ReadAllText(file)));
                foreach (string folder in new[] { target, staged }) Directory.CreateDirectory(Path.Combine(folder, "relay", "dist"));
                File.WriteAllText(Path.Combine(target, "a.exe"), "1"); File.WriteAllText(Path.Combine(target, "mine.txt"), "m");
                File.WriteAllText(Path.Combine(target, "relay", "dist", "relay.cjs"), "1"); File.WriteAllText(Path.Combine(target, "relay", "gone.txt"), "1");
                File.WriteAllText(Path.Combine(staged, "a.exe"), "2"); File.WriteAllText(Path.Combine(staged, "b.txt"), "2");
                File.WriteAllText(Path.Combine(staged, "relay", "dist", "relay.cjs"), "2");
                string before = content(), after = "a.exe=2;b.txt=2;mine.txt=m;relay\\dist\\relay.cjs=2";
                var swap = new FileSwap(target, new[] { "a.exe", "b.txt", "relay", "relay" });
                swap.Stage(staged); swap.Run(); swap.Undo(); FileSwap.Clean(target);
                Equal(before, content());
                swap = new FileSwap(target, new[] { "a.exe", "b.txt", "relay" });
                swap.Stage(staged);
                // the last rename fails: everything goes back
                File.Delete(Path.Combine(target, "b.txt.new"));
                Throws(delegate { swap.Run(); });
                swap.Undo(); FileSwap.Clean(target);
                Equal(before, content());
                swap = new FileSwap(target, new[] { "a.exe", "b.txt", "relay" });
                swap.Stage(staged); swap.Run(); FileSwap.Clean(target);
                Equal(after, content());
            });
        });
        Check("a swap cut short gets the relay of its version back", delegate {
            InFolder(root => {
                Action<string, string> relay = (name, version) => { Directory.CreateDirectory(Path.Combine(root, name)); File.WriteAllText(Path.Combine(root, name, "version.txt"), version); };
                relay("relay", "0.2.2"); relay("relay.old", "0.2.1");
                Equal(false, FileSwap.Heal(root, "0.2.2"));
                Equal(true, FileSwap.Heal(root, "0.2.1"));
                Equal("0.2.1", RelayPackage.VersionOf(Path.Combine(root, "relay")));
                Directory.Delete(Path.Combine(root, "relay"), true); relay("relay.old", "0.2.1");
                Equal(true, FileSwap.Heal(root, "0.2.1"));
                Equal(false, FileSwap.Heal(root, "9.9.9"));
            });
        });
        Check("the lines of the site, however they are pasted", delegate {
            string token = new string('a', 43);
            foreach (string text in new[] {
                "SERVER_URL=https://s.example.com\nSERVER_TOKEN=" + token, "SERVER_TOKEN=" + token + "\r\nSERVER_URL=https://s.example.com/\r\n",
                "  server_url = \"https://s.example.com\"   server_token = '" + token + "'  ", "SERVER_URL:https://s.example.com;SERVER_TOKEN:" + token,
                "\u201CSERVER_URL=https://s.example.com\u201D \u201CSERVER_TOKEN=" + token + "\u201D", "\u200BSERVER_URL=https://s.example.com\u200B\u00A0SERVER_TOKEN=" + token + "\uFEFF" })
            {
                JoinLines lines = JoinLines.Parse(text);
                Equal("", lines.Problem); Equal("https://s.example.com", lines.Url); Equal(token, lines.Token);
            }
            Equal("", JoinLines.Parse("SERVER_URL=http://127.0.0.1:8090 SERVER_TOKEN=" + token).Problem);
            foreach (string text in new[] { null, "", token, "SERVER_URL=https://s.example.com", "SERVER_TOKEN=" + token, "SERVER_URL=http://s.example.com SERVER_TOKEN=" + token, "SERVER_URL=ftp://s SERVER_TOKEN=" + token,
                "SERVER_URL=https://u:p@s.example.com SERVER_TOKEN=" + token, "SERVER_URL=https://s.example.com SERVER_TOKEN=" + token.Substring(12), "SERVER_URL=https://s.example.com SERVER_TOKEN=" + token + "\u00E8", "MY_SERVER_URL=https://s SERVER_TOKEN=" + token })
            {
                string problem = JoinLines.Parse(text).Problem;
                Equal(true, problem.Length > 0); Equal(false, problem.Contains(token.Substring(12)));
            }
        });
        Check("what the site answers, in plain words", delegate {
            Equal("", SiteCheck.Answer("s", 200, "{\"slot\":3}"));
            Equal(true, SiteCheck.Answer("s", 401, "").Contains("New token"));
            Equal(true, SiteCheck.Answer("s", 503, "").Contains("Try again"));
            foreach (int status in new[] { 200, 302, 404 }) Equal(true, SiteCheck.Answer("s", status, "<html>").Contains("Something else answers"));
            Equal(true, SiteCheck.Answer("s", 200, "{\"ok\":true}").Contains("Something else answers"));
        });
        Check("a name with spaces and signs goes through relay.env and back", delegate {
            foreach (string name in new[] { "PC-1", "Front desk #2", "Caff\u00E8 = 1", "O\u2019Brien \"x\"" })
                Equal(name, EnvFile.Parse(EnvFile.With(Latin("HOST_LABEL=\nA=1\n"), EnvFile.ComputerKey, name), EnvFile.ComputerKey));
            Equal("HOST_LABEL='a B=2'\nA=1\n", Latin(EnvFile.With(Latin("HOST_LABEL=\nA=1\n"), EnvFile.ComputerKey, "a\nB=2")));
        });
        Check("the token does not get in the log", delegate {
            InFolder(root => {
                var log = new RotatingLog(Path.Combine(root, "relay.log"), 10000, 1);
                string token = new string('t', 43);
                log.Hide(token); log.Hide(""); log.Hide(null);
                log.Write("crash: Bearer " + token + " x");
                Equal(true, File.ReadAllText(log.FilePath).TrimEnd().EndsWith("crash: Bearer (token) x"));
            });
        });
        Check("a PC without a setup waits for it", delegate {
            RelayView view = RelayView.From(new HostFacts { Phase = HostPhase.NotSetUp }, Now);
            Equal(TrayState.Stopped, view.State); Equal("Not set up yet", view.Title); Equal(true, view.NotSetUp);
            Equal(Verdict.Good, new Probation(Now).Judge(view, Now));
            Equal(false, new BalloonGate().Needed(view));
        });
        Check("the mail has its line, and the icon only when it wants a sign-in", delegate {
            Func<string, string, RelayView> with = (state, mail) => { RelayStatus status = Status(state, 5); status.Mail = mail; return RelayView.From(Running(status, 60), Now); };
            Equal("", with("connected", "").Mail); Equal("", with("connected", "later").Mail);
            Equal("Mail: connected", with("connected", "ok").Mail); Equal("Mail: off", with("connected", "off").Mail);
            Equal("Mail: not working", with("connected", "failed").Mail); Equal(TrayState.Connected, with("connected", "failed").Icon);
            RelayView view = with("connected", "signin");
            Equal("Mail: sign in needed", view.Mail); Equal(TrayState.SignIn, view.Icon); Equal(TrayState.Connected, view.State); Equal("Connected: a@b.it", view.Title);
            Equal(TrayState.Failed, with("failed", "signin").Icon);
            var gate = new BalloonGate();
            Equal(true, gate.Needed(view)); Equal(false, gate.Needed(view)); Equal(false, gate.Needed(with("connected", "ok"))); Equal(true, gate.Needed(view));
            Equal("ok", RelayStatus.Parse("{\"v\":1,\"mail\":\"ok\",\"at\":\"2026-12-25T09:00:00Z\"}").Mail);
        });
        Check("waits grow up to five minutes", delegate {
            Equal(2.0, RelayHost.Backoff(1).TotalSeconds); Equal(8.0, RelayHost.Backoff(3).TotalSeconds); Equal(300.0, RelayHost.Backoff(9).TotalSeconds); Equal(300.0, RelayHost.Backoff(5000).TotalSeconds);
        });
        Check("the log rolls over", delegate {
            InFolder(root => {
                var log = new RotatingLog(Path.Combine(root, "Logs", "relay.log"), 200, 2);
                for (int line = 0; line < 60; line++) log.Write("line " + line);
                string[] names = Directory.GetFiles(Path.Combine(root, "Logs")).Select(Path.GetFileName).OrderBy(name => name, StringComparer.Ordinal).ToArray();
                Equal("relay.1.log,relay.2.log,relay.log", string.Join(",", names));
                Equal(true, File.ReadAllText(log.FilePath).Contains("line 59"));
                Equal(true, Directory.GetFiles(Path.Combine(root, "Logs")).All(file => new FileInfo(file).Length < 300));
            });
        });
        Check("damaged settings do not stop the app", delegate {
            InFolder(root => {
                var storage = new Storage(root);
                storage.SaveSettings(new RelaySettings { DataFolder = "D:\\relay" });
                Equal(Path.Combine(root, "relay"), storage.DataFolder(new RelaySettings()));
                Equal("D:\\relay", storage.LoadSettings().DataFolder);
                File.WriteAllText(Path.Combine(root, "settings.json"), "{\"DataFolder\":");
                Equal("", storage.LoadSettings().DataFolder);
                File.WriteAllText(Path.Combine(root, "settings.json"), "{\"DataFolder\":null}");
                Equal("", storage.LoadSettings().DataFolder);
            });
        });
        Check("every state has its own icon at every taskbar size", delegate {
            foreach (int size in new[] { 16, 18, 20, 24, 28, 32, 40, 48 })
            {
                var seen = new HashSet<string>();
                foreach (TrayState state in Enum.GetValues(typeof(TrayState)))
                    using (Icon icon = Tray.LoadIcon(state, size))
                    using (Bitmap bitmap = icon.ToBitmap())
                    {
                        Equal(size, bitmap.Width);
                        // white marks alone, so that two states never differ by colour only
                        var marks = new StringBuilder();
                        for (int y = 0; y < size; y++) for (int x = 0; x < size; x++) { Color c = bitmap.GetPixel(x, y); marks.Append(c.A > 128 && c.R > 200 && c.G > 200 && c.B > 200 ? '#' : '.'); }
                        Equal(true, marks.ToString().Contains("#"));
                        seen.Add(marks.ToString());
                    }
                Equal(5, seen.Count);
            }
        });
        Check("what a process starts ends with its job", delegate {
            var lines = new List<string>();
            var start = new ProcessStartInfo { FileName = Path.Combine(Environment.SystemDirectory, "cmd.exe"), Arguments = "/c echo up & ping -n 60 127.0.0.1", UseShellExecute = false, CreateNoWindow = true, RedirectStandardOutput = true, RedirectStandardError = true };
            using (var owned = new OwnedProcess(start, line => { lock (lines) lines.Add(line); }))
            {
                Func<int> output = delegate { lock (lines) return lines.Count; };
                for (int wait = 0; wait < 100 && output() < 3; wait++) Thread.Sleep(50);
                Equal(true, output() >= 3);
                owned.Dispose();
                Equal(true, owned.Process.WaitForExit(5000));
                int before = output();
                Thread.Sleep(1500);
                Equal(before, output());
            }
        });
        Check("what is still leaving gets its time, what stays is ended", delegate {
            // cmd ends at once, the ping it leaves behind takes two seconds, or a minute
            foreach (int pings in new[] { 3, 60 })
            {
                var start = new ProcessStartInfo { FileName = Path.Combine(Environment.SystemDirectory, "cmd.exe"), Arguments = "/c start /b ping -n " + pings + " 127.0.0.1", UseShellExecute = false, CreateNoWindow = true, RedirectStandardOutput = true, RedirectStandardError = true };
                var owned = new OwnedProcess(start, line => { });
                Equal(true, owned.Process.WaitForExit(5000));
                Stopwatch watch = Stopwatch.StartNew();
                owned.End(OwnedProcess.Leaving);
                Equal(true, pings == 3 ? watch.ElapsedMilliseconds > 1000 && watch.ElapsedMilliseconds < 4500 : watch.ElapsedMilliseconds >= 4900 && watch.ElapsedMilliseconds < 8000);
            }
        });
        Check("one copy for each data folder", delegate {
            InFolder(root => {
                Equal(SingleInstance.Name(root), SingleInstance.Name(root.ToUpperInvariant() + "\\"));
                Equal(false, SingleInstance.Name(root) == SingleInstance.Name(root + "2"));
                Equal(0, SingleInstance.CloseRunning(root));
            });
        });

        Check("update addresses", delegate {
            Equal("https://servizi.everbright.it/download/TeamsRelay-Windows-x64.zip", Updater.PackageUrl(Updater.CheckUrl(Updater.DefaultUrl)).ToString());
            Equal("http://127.0.0.1:8123/x/P.zip", Updater.PackageUrl(Updater.CheckUrl("http://127.0.0.1:8123/x/P.json")).ToString());
            Throws(delegate { Updater.CheckUrl("http://servizi.everbright.it/download/TeamsRelay-Windows-x64.json"); });
            Throws(delegate { Updater.CheckUrl("https://servizi.everbright.it/download/TeamsRelay-Windows-x64.zip"); });
            Throws(delegate { Updater.CheckUrl("file:///C:/x.json"); });
        });
        Check("published version file", delegate {
            string sha = new string('a', 64), commit = new string('b', 40);
            Equal("0.4.1", Updater.Parse("{\"version\":\"0.4.1\",\"sha256\":\"" + sha + "\",\"bytes\":1234,\"commit\":\"" + commit + "\",\"setup\":{\"file\":\"x\"}}").version);
            Throws(delegate { Updater.Parse("{\"version\":\"0.4.1\",\"sha256\":\"" + sha.ToUpperInvariant() + "\",\"bytes\":1}"); });
            Throws(delegate { Updater.Parse("{\"version\":\"0.4.1 --x\",\"sha256\":\"" + sha + "\",\"bytes\":1}"); });
            Throws(delegate { Updater.Parse("{\"version\":\"0.4.1\\n\",\"sha256\":\"" + sha + "\",\"bytes\":1}"); });
            Throws(delegate { Updater.Parse("{\"version\":\"0.4.1\",\"sha256\":\"" + sha + "\",\"bytes\":0}"); });
            Throws(delegate { Updater.Parse("{\"version\":\"0.4.1\",\"sha256\":\"" + sha + "\",\"bytes\":999999999999}"); });
            Throws(delegate { Updater.Parse("not json"); });
        });
        Check("only a higher version is newer", delegate {
            Equal(true, Updater.IsNewer(new UpdateInfo { version = "0.1.1" }, new Version(0, 1, 0, 0)));
            Equal(false, Updater.IsNewer(new UpdateInfo { version = "0.1.0" }, new Version(0, 1, 0, 0)));
            Equal(false, Updater.IsNewer(new UpdateInfo { version = "0.0.9" }, new Version(0, 1, 0)));
            Equal(true, Updater.IsNewer(new UpdateInfo { version = "0.10.0" }, new Version(0, 9, 9)));
        });
        Check("a ZIP cannot write outside its folder", delegate {
            InFolder(root => {
                string zip = Path.Combine(root, "bad.zip");
                using (ZipArchive archive = ZipFile.Open(zip, ZipArchiveMode.Create)) using (var writer = new StreamWriter(archive.CreateEntry("../out.txt").Open())) writer.Write("x");
                Throws(delegate { Updater.Extract(zip, Path.Combine(root, "files")); });
                Equal(false, File.Exists(Path.Combine(root, "out.txt")));
            });
        });
        Check("package against its manifest", delegate {
            InFolder(root => {
                var info = new UpdateInfo { version = Updater.Current.ToString(3), commit = new string('c', 40) };
                string staged = Package(root, info.commit);
                Updater.VerifyStaged(staged, info);
                Throws(delegate { Updater.VerifyStaged(staged, new UpdateInfo { version = "9.9.9", commit = info.commit }); });
                Throws(delegate { Updater.VerifyStaged(staged, new UpdateInfo { version = info.version, commit = new string('d', 40) }); });
                File.WriteAllText(Path.Combine(staged, "extra.dll"), "x");
                Throws(delegate { Updater.VerifyStaged(staged, info); });
                File.Delete(Path.Combine(staged, "extra.dll"));
                File.WriteAllText(Path.Combine(staged, "README.txt"), "y");
                Throws(delegate { Updater.VerifyStaged(staged, info); });
            });
        });
        Check("download checked by size and SHA-256", delegate {
            InFolder(root => {
                var info = new UpdateInfo { version = Updater.Current.ToString(3), commit = new string('c', 40) };
                string zip = Path.Combine(root, "p.zip");
                ZipFile.CreateFromDirectory(Package(root, info.commit), zip);
                byte[] bytes = File.ReadAllBytes(zip);
                info.bytes = bytes.Length; info.sha256 = Updater.Sha256(zip);
                Uri check = Updater.CheckUrl("http://127.0.0.1:9/TeamsRelay-Windows-x64.json");
                using (var http = new HttpClient(new Served { Body = bytes }))
                {
                    Func<string> prepare = () => Updater.Prepare(http, check, info, Path.Combine(root, "work"), CancellationToken.None).GetAwaiter().GetResult();
                    Equal(true, File.Exists(Path.Combine(prepare(), Updater.ExecutableName)));
                    info.sha256 = new string('f', 64);
                    Throws(delegate { prepare(); });
                    info.sha256 = Updater.Sha256(zip); info.bytes = bytes.Length - 1;
                    Throws(delegate { prepare(); });
                    info.bytes = bytes.Length + 1;
                    Throws(delegate { prepare(); });
                }
            });
        });
        Console.WriteLine(count + " tests passed");
        return 0;
    }
}
