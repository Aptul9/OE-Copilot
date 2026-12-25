using System;
using System.IO;
using System.Reflection;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;
using System.Threading;
using Microsoft.Win32;

namespace TeamsRelayWindows
{
    // One copy per user and data folder, in every session of that user. A second start shows the menu of the running one;
    // the installer asks it to exit, which stops the relay first.
    public sealed class SingleInstance : IDisposable
    {
        readonly Mutex mutex;
        public EventWaitHandle Show { get; private set; }
        public EventWaitHandle Exit { get; private set; }
        public bool Owned { get; private set; }

        public static string Name(string root)
        {
            using (var sha = SHA256.Create())
            using (WindowsIdentity user = WindowsIdentity.GetCurrent())
            {
                byte[] hash = sha.ComputeHash(Encoding.UTF8.GetBytes(Path.GetFullPath(root).TrimEnd('\\').ToLowerInvariant()));
                return "Global\\TeamsRelayWindows-" + user.User.Value + "-" + BitConverter.ToString(hash, 0, 4).Replace("-", "");
            }
        }

        public SingleInstance(string root, int waitMilliseconds)
        {
            string name = Name(root);
            mutex = new Mutex(false, name);
            Show = new EventWaitHandle(false, EventResetMode.AutoReset, name + "-show");
            Exit = new EventWaitHandle(false, EventResetMode.AutoReset, name + "-exit");
            Owned = Take(waitMilliseconds);
            // an exit asked of a copy that was already gone must not end this one
            if (Owned) { Show.Reset(); Exit.Reset(); }
        }

        bool Take(int milliseconds)
        {
            try { return mutex.WaitOne(milliseconds); }
            catch (AbandonedMutexException) { return true; }
        }

        // 0 nothing was running, 1 it stays open, 3 it was running and has closed
        public static int CloseRunning(string root)
        {
            using (var instance = new SingleInstance(root, 0))
            {
                if (instance.Owned) return 0;
                instance.Exit.Set();
                instance.Owned = instance.Take(60000);
                return instance.Owned ? 3 : 1;
            }
        }

        public void Dispose()
        {
            if (Owned) mutex.ReleaseMutex();
            mutex.Dispose(); Show.Dispose(); Exit.Dispose();
        }
    }

    // Called by the per-user installer (TeamsRelay-Windows-x64-Setup.exe) and its uninstaller
    public static class InstallSupport
    {
        public const string StartupKey = @"Software\Microsoft\Windows\CurrentVersion\Run";
        public const string StartupValue = "TeamsRelayWindows";
        public const string UninstallKey = @"Software\Microsoft\Windows\CurrentVersion\Uninstall\{4f3a1c52-6d0e-4b8e-9a77-2f1c0de5b6a4}_is1";

        public static string Exe { get { return Assembly.GetExecutingAssembly().Location; } }

        public static string StartupCommand(string exe) { return "\"" + exe + "\""; }

        // A folder or an engine given empty stays as it is
        public static int ApplySettings(string root, bool startup, string dataFolder, string engine, string exe)
        {
            var storage = new Storage(root);
            RelaySettings settings = storage.LoadSettings();
            if (dataFolder.Length > 0)
            {
                string wrong = DataFolder.Problem(Path.GetFullPath(dataFolder));
                if (wrong.Length > 0) throw new ArgumentException(wrong);
                settings.DataFolder = Path.GetFullPath(dataFolder);
            }
            storage.SaveSettings(settings);
            if (engine.Length > 0) EnvFile.Set(DataFolder.EnvPath(storage.DataFolder(settings)), EnvFile.EngineKey, engine);
            StartAtSignIn(startup, exe);
            storage.Log("install_settings", "startup=" + (startup ? "on" : "off"));
            return 0;
        }

        public static void StartAtSignIn(bool on, string exe)
        {
            using (RegistryKey key = Registry.CurrentUser.CreateSubKey(StartupKey))
            {
                if (on) key.SetValue(StartupValue, StartupCommand(exe));
                else key.DeleteValue(StartupValue, false);
            }
        }

        public static bool StartsAtSignIn()
        {
            using (RegistryKey key = Registry.CurrentUser.OpenSubKey(StartupKey)) return key != null && key.GetValue(StartupValue) != null;
        }

        // Uninstall: the Run value goes only when it starts this copy; one pointing at another copy is left alone
        public static bool RemoveStartupFor(string exe)
        {
            using (RegistryKey key = Registry.CurrentUser.OpenSubKey(StartupKey, true))
            {
                if (key == null) return false;
                string current = key.GetValue(StartupValue) as string;
                if (current == null || !string.Equals(current, StartupCommand(exe), StringComparison.OrdinalIgnoreCase)) return false;
                key.DeleteValue(StartupValue, false);
                return true;
            }
        }

        // After an automatic update of an installed copy, Installed apps shows the version now in the folder
        public static void SyncInstalledVersion(string folder, string version)
        {
            using (RegistryKey key = Registry.CurrentUser.OpenSubKey(UninstallKey, true))
            {
                if (key == null) return;
                string location = key.GetValue("InstallLocation") as string;
                if (location == null || !string.Equals(Path.GetFullPath(location).TrimEnd('\\'), Path.GetFullPath(folder).TrimEnd('\\'), StringComparison.OrdinalIgnoreCase)) return;
                key.SetValue("DisplayVersion", version);
            }
        }
    }
}
