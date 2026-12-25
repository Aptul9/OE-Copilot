using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Runtime.Versioning;
using System.Threading;
using System.Windows.Forms;

[assembly: AssemblyTitle("TeamsRelay Windows")]
[assembly: AssemblyProduct("TeamsRelay Windows")]
// without it the compiler of the Framework leaves the 4.0 behaviour on, old TLS versions included
[assembly: TargetFramework(".NETFramework,Version=v4.8")]

namespace TeamsRelayWindows
{
    // How the app was started, for the update check and the restart after an update
    public sealed class UpdateStart
    {
        public string Url = "", Updated = "", Failed = "", ReadyEvent = "", RestartArguments = "";
        public bool RelayWorked;
    }

    public static class Program
    {
        static string Option(string[] args, string name, string missing)
        {
            int index = Array.IndexOf(args, name);
            return index >= 0 && index + 1 < args.Length ? args[index + 1] : missing;
        }

        [STAThread]
        public static int Main(string[] args)
        {
            int pid;
            if (args.Contains("--send-stop")) return int.TryParse(Option(args, "--send-stop", ""), out pid) ? OwnedProcess.SendStop(pid) : 2;
            string root = Path.GetFullPath(Option(args, "--data-dir", Storage.DefaultRoot));
            try
            {
                if (args.Contains("--apply-update")) return Updater.Apply(Option(args, "--apply-update", ""));
                if (args.Contains("--close-running")) return SingleInstance.CloseRunning(root);
                if (args.Contains("--install-settings")) return InstallSupport.ApplySettings(root, Option(args, "--startup", "off") == "on", Option(args, "--data-folder", ""), Option(args, "--engine", ""), InstallSupport.Exe);
                if (args.Contains("--uninstall-cleanup")) { InstallSupport.RemoveStartupFor(InstallSupport.Exe); return 0; }
            }
            catch (Exception exception)
            {
                try { new Storage(root).Log("helper_failed", exception.Message); } catch (Exception) { }
                return 2;
            }
            return Run(args, root);
        }

        static int Run(string[] args, string root)
        {
            // a restart after an update can overlap for a moment with the copy it replaces
            bool update = args.Contains("--updated") || args.Contains("--update-failed");
            using (var instance = new SingleInstance(root, update ? 20000 : 0))
            {
                if (!instance.Owned) { instance.Show.Set(); return 0; }
                var storage = new Storage(root);
                var restart = new List<string>();
                if (args.Contains("--data-dir")) restart.Add("--data-dir \"" + root + "\"");
                string url = Option(args, "--update-url", Updater.DefaultUrl);
                if (args.Contains("--update-url")) restart.Add("--update-url \"" + url + "\"");
                var start = new UpdateStart { Url = url, Updated = Option(args, "--updated", ""), Failed = Option(args, "--update-failed", ""), ReadyEvent = Option(args, "--ready-event", ""), RelayWorked = args.Contains("--relay-worked"), RestartArguments = string.Join(" ", restart) };
                AppDomain.CurrentDomain.UnhandledException += delegate(object sender, UnhandledExceptionEventArgs failure) { storage.Log("crash", failure.ExceptionObject.ToString()); };
                Application.SetUnhandledExceptionMode(UnhandledExceptionMode.CatchException);
                Application.ThreadException += delegate(object sender, ThreadExceptionEventArgs failure) { storage.Log("ui_error", failure.Exception.ToString()); };
                Application.EnableVisualStyles();
                Application.SetCompatibleTextRenderingDefault(false);
                SynchronizationContext.SetSynchronizationContext(new WindowsFormsSynchronizationContext());
                storage.Log("start", "version=" + Updater.Current.ToString(3));
                using (var tray = new Tray(storage, instance, start))
                {
                    Application.Run(tray);
                    storage.Log("exit", "");
                    return tray.ExitCode;
                }
            }
        }
    }
}
