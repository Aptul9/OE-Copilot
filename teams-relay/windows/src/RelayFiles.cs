using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Text;
using System.Web.Script.Serialization;

namespace TeamsRelayWindows
{
    // relay.env of the relay folder. It holds tokens: only the value asked for leaves this class, nothing of it is logged.
    public static class EnvFile
    {
        public const string EngineKey = "RELAY_ENGINE";
        public const string EngineRust = "rust";
        public const string EngineBrowser = "browser";
        public const string UrlKey = "SERVER_URL", TokenKey = "SERVER_TOKEN", ComputerKey = "HOST_LABEL", BrowserKey = "BROWSER_CHANNEL";
        public const string BrowserEdge = "msedge";

        // one byte per character both ways, so that every other line goes back exactly as it was, whatever its encoding
        static readonly Encoding Bytes = Encoding.GetEncoding(28591);
        const string Utf8Mark = "\u00EF\u00BB\u00BF";

        // Key of a line, null for a comment or anything else; start is where its value begins
        static string KeyOf(string line, out int start)
        {
            start = 0;
            int equals = line.IndexOf('=');
            if (equals < 0) return null;
            string key = line.Substring(0, equals);
            if (key.StartsWith(Utf8Mark, StringComparison.Ordinal)) key = key.Substring(Utf8Mark.Length);
            key = key.Trim();
            if (key.StartsWith("export ", StringComparison.Ordinal)) key = key.Substring(7).Trim();
            if (key.Length == 0 || key[0] == '#') return null;
            start = equals + 1;
            return key;
        }

        static string Clean(string value)
        {
            value = value.Trim();
            if (value.Length > 1 && (value[0] == '"' || value[0] == '\'' || value[0] == '`'))
            {
                int end = value.IndexOf(value[0], 1);
                if (end > 0) return value.Substring(1, end - 1);
            }
            int comment = value.IndexOf('#');
            return (comment < 0 ? value : value.Substring(0, comment)).Trim();
        }

        // The last line of a key wins, as in Node's loadEnvFile
        public static string Parse(byte[] content, string key)
        {
            string found = null;
            foreach (string line in Bytes.GetString(content).Split('\n'))
            {
                int start;
                if (KeyOf(line, out start) == key) found = Encoding.UTF8.GetString(Bytes.GetBytes(Clean(line.Substring(start))));
            }
            return found;
        }

        public static string Read(string path, string key)
        {
            try { return File.Exists(path) ? Parse(File.ReadAllBytes(path), key) : null; }
            catch (IOException) { return null; }
            catch (UnauthorizedAccessException) { return null; }
        }

        // A value as Node reads it back: quoted when it has more than letters, digits and the signs of an address
        static string Written(string value)
        {
            string line = value.Replace("\r", " ").Replace("\n", " ").Replace("'", "\u2019").Trim();
            return System.Text.RegularExpressions.Regex.IsMatch(line, @"^[A-Za-z0-9._~:/+=@\[\]-]*\z") ? line : "'" + line + "'";
        }

        public static byte[] With(byte[] content, string key, string value)
        {
            value = Bytes.GetString(Encoding.UTF8.GetBytes(Written(value)));
            string text = Bytes.GetString(content);
            string[] lines = text.Split('\n');
            bool found = false;
            for (int index = 0; index < lines.Length; index++)
            {
                int start;
                if (KeyOf(lines[index], out start) != key) continue;
                lines[index] = lines[index].Substring(0, start) + value + (lines[index].EndsWith("\r", StringComparison.Ordinal) ? "\r" : "");
                found = true;
            }
            if (found) return Bytes.GetBytes(string.Join("\n", lines));
            string end = text.Contains("\r\n") ? "\r\n" : "\n";
            return Bytes.GetBytes(text + (text.Length == 0 || text.EndsWith("\n", StringComparison.Ordinal) ? "" : end) + key + "=" + value + end);
        }

        public static void Set(string path, string key, string value)
        {
            byte[] before = File.Exists(path) ? File.ReadAllBytes(path) : new byte[0];
            Storage.WriteAtomic(path, With(before, key, value));
        }
    }

    // The folder the relay runs in: relay.env and state/. Its program is elsewhere (RelayPackage).
    public static class DataFolder
    {
        public static string EnvPath(string folder) { return Path.Combine(folder, "relay.env"); }

        // Same rule as loadConfig in app/src/local/config.ts: the process environment, then relay.env; state-N for INSTANCE=N
        public static string StateDir(string folder, Func<string, string> environment)
        {
            Func<string, string> value = key => { string own = environment(key); return own ?? EnvFile.Read(EnvPath(folder), key) ?? ""; };
            string state = value("STATE_DIR");
            int instance;
            if (state.Length == 0) state = int.TryParse(value("INSTANCE"), NumberStyles.None, CultureInfo.InvariantCulture, out instance) && instance > 0 ? "state-" + instance : "state";
            return Path.GetFullPath(Path.Combine(folder, state));
        }

        // "" when it can be used; a chosen folder is never filled by this app, a wrong choice would get keys of its own
        public static string Problem(string folder)
        {
            if (!Directory.Exists(folder)) return "Data folder not found: " + folder;
            return File.Exists(EnvPath(folder)) ? "" : "No relay.env in the data folder " + folder;
        }
    }

    // The relay that comes with this version of the app, in relay/ beside the executable: its own Node.js, dist/relay.cjs
    // with its packages, and the executables of the Rust engine
    public sealed class RelayPackage
    {
        public const string FolderName = "relay";
        public const string VersionFile = "version.txt";
        // where relay.cjs finds teamsrelay-light.exe and teamsrelay-calling.exe (RELAY_ENGINE_DIR in app/src/local/config.ts)
        public const string EngineDirKey = "RELAY_ENGINE_DIR";

        public string Root { get; private set; }
        public RelayPackage(string programFolder) { Root = Path.Combine(programFolder, FolderName); }

        public string Node { get { return Path.Combine(Root, "node.exe"); } }
        public string Script { get { return Path.Combine(Root, "dist", "relay.cjs"); } }
        public string EngineDir { get { return Path.Combine(Root, "dist"); } }
        public string SetupScript { get { return Path.Combine(Root, "scripts", "relay-setup.mjs"); } }
        public string EnvExample { get { return Path.Combine(Root, "relay.env.example"); } }

        public string Problem()
        {
            foreach (string file in new[] { Node, Script }) if (!File.Exists(file)) return "The relay is missing from the program folder (" + file + "): install the app again";
            return "";
        }

        public static string VersionOf(string folder)
        {
            string file = Path.Combine(folder, VersionFile);
            return File.Exists(file) ? File.ReadAllText(file).Trim() : "";
        }
    }
    // STATE_DIR/status.json, written by the relay every 30 seconds and at each change
    public sealed class RelayStatus
    {
        public string State = "", Detail = "", Account = "", Engine = "";
        public DateTime At;
        // a call is under way on this relay
        public bool Busy;
        // the mail of the account: ok, off, signin or failed; empty from a relay without it
        public string Mail = "";

        public static RelayStatus Parse(string json)
        {
            var values = new JavaScriptSerializer().DeserializeObject(json ?? "") as Dictionary<string, object>;
            if (values == null) throw new InvalidDataException("status.json is not an object.");
            object version;
            if (!values.TryGetValue("v", out version) || !object.Equals(version, 1)) throw new InvalidDataException("status.json has a version this app does not know.");
            var status = new RelayStatus { State = Text(values, "state"), Detail = Text(values, "detail"), Account = Text(values, "account"), Engine = Text(values, "engine") };
            status.Mail = Text(values, "mail");
            object busy;
            status.Busy = values.TryGetValue("busy", out busy) && object.Equals(busy, true);
            DateTimeOffset at;
            if (!DateTimeOffset.TryParse(Text(values, "at"), CultureInfo.InvariantCulture, DateTimeStyles.AssumeUniversal, out at)) throw new InvalidDataException("status.json has no valid time.");
            status.At = at.UtcDateTime;
            return status;
        }

        static string Text(Dictionary<string, object> values, string key)
        {
            object value;
            return values.TryGetValue(key, out value) ? value as string ?? "" : "";
        }

        // null when absent or caught half written: the caller keeps the last one it read, which then grows old by itself
        public static RelayStatus Read(string stateDir)
        {
            try { return Parse(ReadShared(Path.Combine(stateDir, "status.json"))); }
            catch (IOException) { return null; }
            catch (UnauthorizedAccessException) { return null; }
            catch (ArgumentException) { return null; }
            catch (InvalidOperationException) { return null; }
        }

        internal static string ReadShared(string path)
        {
            using (var stream = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete))
            using (var reader = new StreamReader(stream, Encoding.UTF8))
                return reader.ReadToEnd();
        }
    }

    // STATE_DIR/relay.lock: the process of the relay that already runs on this state folder (app/src/local/lock.ts)
    public static class RelayLock
    {
        static readonly TimeSpan Stale = TimeSpan.FromMinutes(2);

        // Pid of a running relay that holds the lock, 0 when it is free, left behind or held by a sign-in, which the relay
        // waits for by itself. A lock judged free here is still judged by the relay when it starts.
        public static int Holder(string stateDir, DateTime nowUtc, Func<int, bool> alive)
        {
            string path = Path.Combine(stateDir, "relay.lock");
            try
            {
                var values = new JavaScriptSerializer().DeserializeObject(RelayStatus.ReadShared(path)) as Dictionary<string, object>;
                object pid, mode;
                if (values == null || !values.TryGetValue("pid", out pid) || !(pid is int) || !values.TryGetValue("mode", out mode) || !object.Equals(mode, "relay")) return 0;
                if (nowUtc - File.GetLastWriteTimeUtc(path) > Stale) return 0;
                return alive((int)pid) ? (int)pid : 0;
            }
            catch (IOException) { return 0; }
            catch (UnauthorizedAccessException) { return 0; }
            catch (ArgumentException) { return 0; }
            catch (InvalidOperationException) { return 0; }
        }

        public static bool Alive(int pid)
        {
            try { using (Process process = Process.GetProcessById(pid)) return !process.HasExited; }
            catch (ArgumentException) { return false; }
            catch (System.ComponentModel.Win32Exception) { return true; }
        }
    }
}
