using System;
using System.IO;
using System.Text;
using System.Web.Script.Serialization;

namespace TeamsRelayWindows
{
    public sealed class RelaySettings
    {
        // relay.env and state/ of the relay; empty: the folder of this app, made at the first start
        public string DataFolder { get; set; }
        // a published version that did not start here: not installed again by itself
        public string RefusedVersion { get; set; }
        // the setup window opened by itself once: from then on only from the menu
        public bool SetupShown { get; set; }
        public RelaySettings() { DataFolder = ""; RefusedVersion = ""; }
    }

    // The output of the relay and the events of this app, one file that rolls over by size: relay.log, relay.1.log, ...
    public sealed class RotatingLog
    {
        readonly object gate = new object();
        readonly long maxBytes;
        readonly int keep;
        volatile string secret = "";
        public string FilePath { get; private set; }

        public RotatingLog(string path, long maxBytes, int keep)
        {
            FilePath = path;
            this.maxBytes = maxBytes;
            this.keep = keep;
            Directory.CreateDirectory(Path.GetDirectoryName(path));
        }

        string Older(int index) { return Path.ChangeExtension(FilePath, index + Path.GetExtension(FilePath)); }

        void Rotate()
        {
            var current = new FileInfo(FilePath);
            if (!current.Exists || current.Length < maxBytes) return;
            File.Delete(Older(keep));
            for (int index = keep - 1; index >= 1; index--) if (File.Exists(Older(index))) File.Move(Older(index), Older(index + 1));
            File.Move(FilePath, Older(1));
        }

        // The token of the site: whatever writes it, the relay or an error of this app, it does not get to the file
        public void Hide(string value) { if (!string.IsNullOrEmpty(value) && value.Length >= 16) secret = value; }

        // A log that cannot be written never stops the relay
        public void Write(string line)
        {
            if (secret.Length > 0) line = line.Replace(secret, "(token)");
            lock (gate)
            {
                try { Rotate(); } catch (IOException) { } catch (UnauthorizedAccessException) { }
                try
                {
                    using (var stream = new FileStream(FilePath, FileMode.Append, FileAccess.Write, FileShare.ReadWrite | FileShare.Delete))
                    using (var writer = new StreamWriter(stream, new UTF8Encoding(false)))
                        writer.WriteLine(DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss") + " " + line);
                }
                catch (IOException) { }
                catch (UnauthorizedAccessException) { }
            }
        }
    }

    public sealed class Storage
    {
        public string Root { get; private set; }
        public RotatingLog Output { get; private set; }

        public Storage(string root)
        {
            Root = root;
            Directory.CreateDirectory(Root);
            Output = new RotatingLog(Path.Combine(Root, "Logs", "relay.log"), 2 * 1024 * 1024, 4);
        }

        public static string DefaultRoot { get { return Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "TeamsRelayWindows"); } }

        public string DefaultDataFolder { get { return Path.Combine(Root, "relay"); } }

        public string DataFolder(RelaySettings settings) { return settings.DataFolder.Length > 0 ? settings.DataFolder : DefaultDataFolder; }

        string SettingsPath { get { return Path.Combine(Root, "settings.json"); } }

        public static void WriteAtomic(string path, byte[] value)
        {
            string temp = path + "." + System.Diagnostics.Process.GetCurrentProcess().Id + ".tmp";
            try
            {
                File.WriteAllBytes(temp, value);
                if (File.Exists(path)) File.Replace(temp, path, null);
                else File.Move(temp, path);
            }
            finally { File.Delete(temp); }
        }

        public static void WriteAtomic(string path, string value) { WriteAtomic(path, new UTF8Encoding(false).GetBytes(value)); }

        public RelaySettings LoadSettings()
        {
            if (!File.Exists(SettingsPath)) return new RelaySettings();
            try
            {
                RelaySettings settings = new JavaScriptSerializer().Deserialize<RelaySettings>(File.ReadAllText(SettingsPath)) ?? new RelaySettings();
                settings.DataFolder = settings.DataFolder ?? "";
                settings.RefusedVersion = settings.RefusedVersion ?? "";
                return settings;
            }
            catch (ArgumentException) { Log("settings_unreadable", SettingsPath); }
            catch (InvalidOperationException) { Log("settings_unreadable", SettingsPath); }
            return new RelaySettings();
        }

        public void SaveSettings(RelaySettings settings) { WriteAtomic(SettingsPath, new JavaScriptSerializer().Serialize(settings)); }

        public void Log(string status, string detail) { Output.Write("tray: " + status + (string.IsNullOrEmpty(detail) ? "" : " " + detail)); }
    }
}
