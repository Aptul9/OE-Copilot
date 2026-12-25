using System;
using System.Collections.Generic;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;
using System.Linq;
using System.Net.Http;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Forms;
using TeamsRelayWindows;

// The setup window with the supervisor behind it, for tools/test-setup.ps1: a program folder with tests/fake-relay.cjs, an
// empty settings folder and tests/fake-site.mjs. Everything runs on a desktop of its own, which nobody sees and which takes
// no focus; the pictures are drawn from the window. The clipboard, the start at sign-in and the browser are not touched.
public static class SetupTests
{
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern IntPtr CreateDesktop(string name, IntPtr device, IntPtr mode, int flags, uint access, IntPtr attributes);
    [DllImport("user32.dll", SetLastError = true)] static extern bool SetThreadDesktop(IntPtr desktop);

    static string program, root, site, token, second, pictures;
    static readonly List<string> seen = new List<string>();
    static readonly List<string> forgotten = new List<string>();
    static readonly List<bool> starts = new List<bool>();
    static RelayHost host;
    static Storage storage;
    static int failures = 1;

    static void Equal<T>(string what, T expected, T actual) { if (!object.Equals(expected, actual)) throw new Exception(what + ": expected " + expected + "; got " + actual); }
    static void True(string what, bool good) { if (!good) throw new Exception(what); }

    static void Until(string what, Func<bool> condition, int seconds = 30)
    {
        for (DateTime until = DateTime.UtcNow.AddSeconds(seconds); !condition(); Thread.Sleep(20))
        {
            Application.DoEvents();
            if (DateTime.UtcNow > until) throw new Exception("Timed out: " + what);
        }
    }

    static string Env { get { return DataFolder.EnvPath(storage.DefaultDataFolder); } }
    static string Log { get { return File.Exists(storage.Output.FilePath) ? File.ReadAllText(storage.Output.FilePath) : ""; } }
    static void Relay(string json) { File.WriteAllText(Path.Combine(storage.DefaultDataFolder, "control.json"), json); }
    static string Lines(string address, string key) { return "SERVER_URL=" + address + "\nSERVER_TOKEN=" + key; }

    static SetupWindow Open(SetupStart start)
    {
        HttpClient http = SiteCheck.Client();
        var window = new SetupWindow(start, new SetupActions
        {
            Check = (lines, cancel) => SiteCheck.Run(http, lines, cancel), Apply = host.SetUp, SignIn = host.SignIn, Facts = () => host.Facts,
            StartAtSignIn = starts.Add, OpenSite = address => { }, ForgetToken = forgotten.Add
        }, Tray.LoadIcon(TrayState.Connected, 16));
        window.Show();
        Application.DoEvents();
        return window;
    }

    static IEnumerable<Control> All(Control parent) { return parent.Controls.Cast<Control>().SelectMany(child => new[] { child }.Concat(All(child))); }

    // A picture of the window without its frame, and every text in it for the search for the token
    static void Picture(SetupWindow window, string name)
    {
        Application.DoEvents();
        seen.Add(window.Text);
        seen.AddRange(All(window).Select(control => control.Text));
        using (var whole = new Bitmap(window.Width, window.Height))
        {
            window.DrawToBitmap(whole, new Rectangle(0, 0, whole.Width, whole.Height));
            Point client = window.PointToScreen(Point.Empty);
            var inside = new Rectangle(client.X - window.Left, client.Y - window.Top, window.ClientSize.Width, window.ClientSize.Height);
            using (Bitmap cut = whole.Clone(inside, whole.PixelFormat)) cut.Save(Path.Combine(pictures, name + ".png"), ImageFormat.Png);
        }
    }

    static void Go(SetupWindow window, string what, Func<bool> after) { var ignored = window.GoOn(); Until(what, after); }

    static void Run()
    {
        storage = new Storage(root);
        host = new RelayHost(storage, new RelayPackage(program));
        host.Start();
        Until("not set up", () => host.Facts.Phase == HostPhase.NotSetUp);
        True("a relay started before the setup", !File.Exists(Env) && !Log.Contains("relay_started"));

        SetupWindow window = Open(new SetupStart { Computer = "OFFICE-PC" });
        Equal("name", "OFFICE-PC", window.ComputerName);
        Equal("ready without lines", false, window.CanGoOn);
        Picture(window, "1-join");
        window.Take("hello");
        True("other text", window.Message.Contains("not the lines") && !window.CanGoOn);
        window.Take("SERVER_URL=" + site);
        True("one line", window.Message.Contains("SERVER_TOKEN is missing") && !window.CanGoOn);
        window.Take(Lines(site, token.Substring(0, 20)));
        True("cut token", window.Message.Contains("cut or damaged") && !window.CanGoOn && !window.Message.Contains(token.Substring(0, 20)));
        Picture(window, "2-wrong-paste");

        // wrong token: said, nothing written
        window.Take(Lines(site, new string('w', 43)));
        Go(window, "wrong token", () => window.Message.Contains("does not know this token"));
        True("written with a wrong token", !File.Exists(Env) && window.CanGoOn && window.Current == SetupWindow.Page.Join);
        Picture(window, "3-wrong-token");

        // nothing listens there
        window.Take(Lines("http://127.0.0.1:9", token));
        Go(window, "server unreachable", () => window.Message.Contains("cannot be reached"));
        True("written without a site", !File.Exists(Env));
        Picture(window, "4-unreachable");

        // the lines as they come out of a chat: other order, quotes, spaces
        window.ComputerName = "Reception d\u00EC sotto #2";
        window.Take("  SERVER_TOKEN = \"" + token + "\"   SERVER_URL: '" + site + "/' ");
        Equal("problem", "", window.Message);
        True("field", window.PasteField.Contains(site) && window.PasteField.Contains("\u2022\u2022\u2022") && !window.PasteField.Contains(token));
        Picture(window, "5-pasted");
        Go(window, "sign-in page", () => window.Current == SetupWindow.Page.SignIn);
        Until("sign-in window", () => window.Message.StartsWith("Waiting for the sign-in"));
        True("the relay did not get its sign-in", Log.Contains("fake: sign-in window open"));
        byte[] env = File.ReadAllBytes(Env);
        Equal("url", site, EnvFile.Parse(env, "SERVER_URL")); Equal("token", token, EnvFile.Parse(env, "SERVER_TOKEN"));
        Equal("engine", "rust", EnvFile.Parse(env, "RELAY_ENGINE")); Equal("browser", "msedge", EnvFile.Parse(env, "BROWSER_CHANNEL"));
        Equal("computer", "Reception d\u00EC sotto #2", EnvFile.Parse(env, "HOST_LABEL"));
        string state = Path.Combine(storage.DefaultDataFolder, "state");
        True("keys", File.Exists(Path.Combine(state, "token")) && File.Exists(Path.Combine(state, "vapid", "private_key.pem")));
        Equal("forgotten", token, forgotten.Single()); Equal("start at sign-in", true, starts.Single());
        Picture(window, "6-sign-in");

        // the browser window closed before the end
        Relay("{\"login\":1,\"state\":\"signin\"}");
        Until("sign-in cancelled", () => window.Message.Contains("not finished") && window.NextLabel == "Sign in again" && window.CanGoOn);
        Picture(window, "7-cancelled");

        Until("relay of the cancelled sign-in", () => host.Facts.Phase == HostPhase.Running);
        Relay("{\"login\":0,\"state\":\"connected\",\"account\":\"name@example.com\"}");
        Go(window, "end", () => window.Current == SetupWindow.Page.Done);
        Equal("heading", "Connected as name@example.com", window.Heading);
        Picture(window, "8-connected");
        window.Close();

        // again, with a new token: that line alone, and no sign-in
        env = File.ReadAllBytes(Env);
        int logins = Count("sign_in_started");
        window = Open(new SetupStart { Joined = true, Site = site, Account = "name@example.com", Computer = "Reception d\u00EC sotto #2", AtSignIn = false });
        window.OtherAccount = true;
        Picture(window, "9-again");
        window.OtherAccount = false;
        window.Take(Lines(site, second));
        Go(window, "joining", () => window.Current == SetupWindow.Page.SignIn);
        Equal("heading", "Joining the site", window.Heading);
        Until("again", () => window.Current == SetupWindow.Page.Done);
        Equal("other lines", System.Text.Encoding.UTF8.GetString(env).Replace(token, second), File.ReadAllText(Env));
        Equal("sign-ins", logins, Count("sign_in_started"));
        Equal("start at sign-in", false, starts.Last());
        window.Close();

        // another Teams account: a state folder of its own, the one before put aside, a sign-in
        window = Open(new SetupStart { Joined = true, Site = site, Computer = "x" });
        window.OtherAccount = true;
        window.Take(Lines(site, token));
        Go(window, "other account", () => window.Current == SetupWindow.Page.Done);
        Equal("sign-ins", logins + 1, Count("sign_in_started"));
        Equal("state put aside", 1, Directory.GetDirectories(storage.DefaultDataFolder, "state-before-*").Length);
        window.Close();

        // closed while the site is being asked: nothing is written
        env = File.ReadAllBytes(Env);
        window = Open(new SetupStart { Joined = true, Site = site, Computer = "x" });
        window.Take(Lines(site, second));
        var left = window.GoOn();
        window.Close();
        Until("left alone", () => left.IsCompleted);
        True("written after closing", env.SequenceEqual(File.ReadAllBytes(Env)));

        storage.Log("test", "an error that names " + token);
        foreach (string secret in new[] { token, second })
        {
            True("token in the log", !Log.Contains(secret));
            True("token in the window", !seen.Any(text => text.Contains(secret)));
        }
        failures = 0;
    }

    static int Count(string what) { return Log.Split(new[] { "tray: " + what }, StringSplitOptions.None).Length - 1; }

    public static int Main(string[] args)
    {
        program = args[0]; root = args[1]; site = args[2]; token = args[3]; second = args[4]; pictures = args[5];
        var thread = new Thread(delegate() {
            IntPtr desktop = CreateDesktop("teamsrelay-setup-tests", IntPtr.Zero, IntPtr.Zero, 0, 0x10000000, IntPtr.Zero);
            if (desktop == IntPtr.Zero || !SetThreadDesktop(desktop)) { Console.Error.WriteLine("No desktop for the test: " + Marshal.GetLastWin32Error()); return; }
            Application.EnableVisualStyles();
            // DoEvents would take the context of this thread away with it
            WindowsFormsSynchronizationContext.AutoInstall = false;
            SynchronizationContext.SetSynchronizationContext(new WindowsFormsSynchronizationContext());
            try { Run(); Console.WriteLine("setup window: passed"); }
            catch (Exception exception) { Console.Error.WriteLine(exception.Message + "\n" + exception.StackTrace); }
            finally { if (host != null) { host.End(); host.Ended.WaitOne(40000); } }
        });
        // not a single-threaded apartment: its hidden COM window would tie the thread to the desktop of the user
        thread.SetApartmentState(ApartmentState.MTA);
        thread.Start();
        thread.Join();
        return failures;
    }
}
