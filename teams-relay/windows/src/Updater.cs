using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Net;
using System.Net.Http;
using System.Reflection;
using System.Security.Cryptography;
using System.Text.RegularExpressions;
using System.Threading;
using System.Threading.Tasks;
using System.Web.Script.Serialization;

namespace TeamsRelayWindows
{
    // Published next to the ZIP by CI: TeamsRelay-Windows-x64.json
    public sealed class UpdateInfo
    {
        public string version { get; set; }
        public string sha256 { get; set; }
        public long bytes { get; set; }
        public string commit { get; set; }
    }

    // Written by the running app, read by the helper copy that swaps the files after the app has exited
    public sealed class UpdatePlan
    {
        public string Staged { get; set; }
        public string Target { get; set; }
        public int WaitPid { get; set; }
        public string DataRoot { get; set; }
        public string Version { get; set; }
        public string RestartArguments { get; set; }
    }

    public static class Updater
    {
        public const string DefaultUrl = "https://servizi.everbright.it/download/TeamsRelay-Windows-x64.json";
        public const string ExecutableName = "TeamsRelay.Windows.exe";
        public const long MaxPackageBytes = 50L * 1024 * 1024;
        public static readonly TimeSpan CheckEvery = TimeSpan.FromHours(4);
        static readonly TimeSpan StartWait = TimeSpan.FromSeconds(60);

        public static Version Current { get { Version v = typeof(Updater).Assembly.GetName().Version; return new Version(v.Major, v.Minor, v.Build); } }

        // The proxy and the certificate roots are the ones of Windows
        public static HttpClient Client()
        {
            var http = new HttpClient(new HttpClientHandler { DefaultProxyCredentials = CredentialCache.DefaultCredentials }) { Timeout = TimeSpan.FromMinutes(10) };
            http.DefaultRequestHeaders.UserAgent.ParseAdd("TeamsRelay-Windows/" + Current.ToString(3));
            return http;
        }

        // https anywhere; plain http only on this machine, for tests against a local server
        public static Uri CheckUrl(string value)
        {
            Uri uri;
            if (!Uri.TryCreate(value ?? "", UriKind.Absolute, out uri)) throw new ArgumentException("Update address not valid.");
            if (uri.Scheme != Uri.UriSchemeHttps && !(uri.Scheme == Uri.UriSchemeHttp && uri.IsLoopback)) throw new ArgumentException("Update address not safe: https is needed.");
            if (!uri.AbsolutePath.EndsWith(".json", StringComparison.OrdinalIgnoreCase)) throw new ArgumentException("The update address must name the .json file.");
            return uri;
        }

        public static Uri PackageUrl(Uri check)
        {
            var builder = new UriBuilder(check) { Query = "" };
            builder.Path = builder.Path.Substring(0, builder.Path.Length - ".json".Length) + ".zip";
            return builder.Uri;
        }

        public static UpdateInfo Parse(string json)
        {
            UpdateInfo info = new JavaScriptSerializer().Deserialize<UpdateInfo>(json ?? "");
            if (info == null || !Regex.IsMatch(info.version ?? "", @"^\d{1,4}\.\d{1,4}\.\d{1,6}\z")) throw new InvalidDataException("Published version not valid.");
            if (!Regex.IsMatch(info.sha256 ?? "", @"^[0-9a-f]{64}\z")) throw new InvalidDataException("Published SHA-256 not valid.");
            if (info.bytes <= 0 || info.bytes > MaxPackageBytes) throw new InvalidDataException("Published size not valid.");
            if (info.commit != null && !Regex.IsMatch(info.commit, @"^[0-9a-f]{40}\z")) throw new InvalidDataException("Published commit not valid.");
            return info;
        }

        public static bool IsNewer(UpdateInfo info, Version current)
        {
            return info != null && new Version(info.version) > new Version(current.Major, current.Minor, Math.Max(0, current.Build));
        }

        public static async Task<UpdateInfo> Fetch(HttpClient http, Uri check, CancellationToken cancel)
        {
            using (HttpResponseMessage response = await http.GetAsync(check, HttpCompletionOption.ResponseHeadersRead, cancel))
            {
                response.EnsureSuccessStatusCode();
                if (response.Content.Headers.ContentLength > 65536) throw new InvalidDataException("Update description too large.");
                return Parse(await response.Content.ReadAsStringAsync());
            }
        }

        // Download, SHA-256 against the published value, extraction and per-file check against package-manifest.json.
        // Returns the folder with the verified program files; nothing outside workRoot is touched.
        public static async Task<string> Prepare(HttpClient http, Uri check, UpdateInfo info, string workRoot, CancellationToken cancel)
        {
            string work = Path.Combine(workRoot, info.version + "-" + Guid.NewGuid().ToString("N").Substring(0, 8));
            Directory.CreateDirectory(work);
            string zip = Path.Combine(work, "package.zip");
            using (HttpResponseMessage response = await http.GetAsync(PackageUrl(check), HttpCompletionOption.ResponseHeadersRead, cancel))
            {
                response.EnsureSuccessStatusCode();
                using (Stream input = await response.Content.ReadAsStreamAsync())
                using (Stream output = File.Create(zip))
                {
                    var buffer = new byte[81920]; long total = 0; int read;
                    while ((read = await input.ReadAsync(buffer, 0, buffer.Length, cancel)) > 0)
                    {
                        total += read;
                        if (total > info.bytes) throw new InvalidDataException("Package larger than the published one.");
                        await output.WriteAsync(buffer, 0, read, cancel);
                    }
                }
            }
            string staged = Path.Combine(work, "files");
            await Task.Run(delegate {
                if (new FileInfo(zip).Length != info.bytes) throw new InvalidDataException("Package incomplete.");
                if (Sha256(zip) != info.sha256) throw new InvalidDataException("SHA-256 of the package differs from the published one: update refused.");
                Extract(zip, staged);
                VerifyStaged(staged, info);
            });
            return staged;
        }

        public static string Sha256(string path)
        {
            using (var sha = SHA256.Create())
            using (Stream stream = File.OpenRead(path))
                return BitConverter.ToString(sha.ComputeHash(stream)).Replace("-", "").ToLowerInvariant();
        }

        static string SafePath(string root, string relative)
        {
            string clean = (relative ?? "").Replace('\\', '/');
            if (clean.Length == 0 || clean.StartsWith("/") || clean.Contains(":") || clean.Split('/').Any(part => part == ".." || part == ".")) throw new InvalidDataException("Unsafe path in the package: " + relative);
            string full = Path.GetFullPath(Path.Combine(root, clean.Replace('/', Path.DirectorySeparatorChar)));
            string prefix = Path.GetFullPath(root).TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar;
            if (!full.StartsWith(prefix, StringComparison.OrdinalIgnoreCase)) throw new InvalidDataException("Unsafe path in the package: " + relative);
            return full;
        }

        public static void Extract(string zip, string destination)
        {
            Directory.CreateDirectory(destination);
            using (ZipArchive archive = ZipFile.OpenRead(zip))
            {
                foreach (ZipArchiveEntry entry in archive.Entries)
                {
                    string path = SafePath(destination, entry.FullName.TrimEnd('/', '\\'));
                    if (entry.FullName.EndsWith("/") || entry.FullName.EndsWith("\\")) { Directory.CreateDirectory(path); continue; }
                    Directory.CreateDirectory(Path.GetDirectoryName(path));
                    entry.ExtractToFile(path, false);
                }
            }
        }

        public static List<string> ManifestFiles(string staged, UpdateInfo info)
        {
            var manifest = new JavaScriptSerializer().Deserialize<Dictionary<string, object>>(File.ReadAllText(Path.Combine(staged, "package-manifest.json")));
            if (!object.Equals(manifest["version"], info.version)) throw new InvalidDataException("Version in the package differs from the published one.");
            if (info.commit != null && !object.Equals(manifest["commit"], info.commit)) throw new InvalidDataException("Commit in the package differs from the published one.");
            var files = new List<string>();
            foreach (object item in (System.Collections.ArrayList)manifest["files"])
            {
                var file = (Dictionary<string, object>)item;
                string relative = (string)file["path"];
                string path = SafePath(staged, relative);
                if (!File.Exists(path) || new FileInfo(path).Length != Convert.ToInt64(file["bytes"]) || Sha256(path) != (string)file["sha256"]) throw new InvalidDataException("Package file does not match the manifest: " + relative);
                files.Add(relative.Replace('\\', '/'));
            }
            return files;
        }

        public static void VerifyStaged(string staged, UpdateInfo info)
        {
            List<string> files = ManifestFiles(staged, info);
            if (Directory.GetFiles(staged, "*", SearchOption.AllDirectories).Length != files.Count + 1) throw new InvalidDataException("The package holds files outside its manifest.");
            if (!files.Contains(ExecutableName)) throw new InvalidDataException("No executable in the package.");
            Version exe = AssemblyName.GetAssemblyName(Path.Combine(staged, ExecutableName)).Version;
            if (new Version(exe.Major, exe.Minor, exe.Build).ToString() != info.version) throw new InvalidDataException("Version of the executable differs from the published one.");
        }

        public static bool CanWrite(string folder)
        {
            string probe = Path.Combine(folder, ".teamsrelay-update-" + Guid.NewGuid().ToString("N"));
            try { File.WriteAllText(probe, ""); File.Delete(probe); return true; }
            catch (Exception) { return false; }
        }

        // The running exe cannot overwrite itself: a copy of it in the work folder does the swap once this process is gone
        public static ProcessStartInfo Launch(UpdatePlan plan, string workRoot)
        {
            string helper = Path.Combine(workRoot, "helper-" + Guid.NewGuid().ToString("N").Substring(0, 8));
            Directory.CreateDirectory(helper);
            string self = Assembly.GetExecutingAssembly().Location;
            string exe = Path.Combine(helper, ExecutableName);
            File.Copy(self, exe);
            if (File.Exists(self + ".config")) File.Copy(self + ".config", exe + ".config");
            string planPath = Path.Combine(helper, "plan.json");
            Storage.WriteAtomic(planPath, new JavaScriptSerializer().Serialize(plan));
            return new ProcessStartInfo { FileName = exe, Arguments = "--apply-update \"" + planPath + "\"", UseShellExecute = false, CreateNoWindow = true, WorkingDirectory = helper };
        }

        // Earlier downloads and helpers; whatever is still in use stays for the next try
        public static void Clean(string workRoot)
        {
            if (!Directory.Exists(workRoot)) return;
            foreach (string folder in Directory.GetDirectories(workRoot))
            {
                try { Directory.Delete(folder, true); } catch (Exception) { }
            }
        }

        static void Retry(Action action)
        {
            for (int attempt = 1; ; attempt++)
            {
                try { action(); return; }
                catch (IOException) { if (attempt >= 40) throw; }
                catch (UnauthorizedAccessException) { if (attempt >= 40) throw; }
                Thread.Sleep(250);
            }
        }

        static IEnumerable<Process> Running(string exe)
        {
            int self = Process.GetCurrentProcess().Id;
            foreach (Process process in Process.GetProcessesByName(Path.GetFileNameWithoutExtension(ExecutableName)))
            {
                string path = null;
                try { if (process.Id != self) path = process.MainModule.FileName; } catch (Exception) { }
                if (path != null && string.Equals(Path.GetFullPath(path), exe, StringComparison.OrdinalIgnoreCase)) yield return process;
            }
        }

        static ProcessStartInfo Restart(UpdatePlan plan, string more)
        {
            return new ProcessStartInfo { FileName = Path.GetFullPath(Path.Combine(plan.Target, ExecutableName)), Arguments = ((plan.RestartArguments ?? "") + " " + more).Trim(), UseShellExecute = false, WorkingDirectory = plan.Target };
        }

        // The new version counts as started once its tray icon is up, which it says through the event. One that crashes,
        // hangs or cannot be run at all is ended, so that its files can be replaced again.
        static void StartNew(UpdatePlan plan)
        {
            string name = "Local\\TeamsRelayWindows-ready-" + Guid.NewGuid().ToString("N");
            using (var ready = new EventWaitHandle(false, EventResetMode.ManualReset, name))
            using (Process app = Process.Start(Restart(plan, "--updated " + plan.Version + " --ready-event " + name)))
            {
                DateTime until = DateTime.UtcNow + StartWait;
                while (!ready.WaitOne(250))
                {
                    if (app.HasExited) throw new InvalidOperationException("Version " + plan.Version + " ended at start (exit code " + app.ExitCode + ").");
                    if (DateTime.UtcNow < until) continue;
                    app.Kill();
                    app.WaitForExit(10000);
                    throw new TimeoutException("Version " + plan.Version + " did not start within " + StartWait.TotalSeconds + " s.");
                }
            }
        }

        // Helper mode. Waits for the app to exit, swaps only the files listed in the verified manifest and starts the new
        // version. When the swap or that start fails, the previous files go back and the previous version starts again.
        public static int Apply(string planPath)
        {
            UpdatePlan plan = new JavaScriptSerializer().Deserialize<UpdatePlan>(File.ReadAllText(planPath));
            var storage = new Storage(plan.DataRoot);
            string targetExe = Path.GetFullPath(Path.Combine(plan.Target, ExecutableName));
            var written = new List<string>();
            string backup = plan.Staged + ".previous";
            try
            {
                try
                {
                    using (Process app = Process.GetProcessById(plan.WaitPid))
                        if (!app.WaitForExit(120000)) { storage.Log("update_failed", "TeamsRelay did not close: update cancelled."); return 1; }
                }
                catch (ArgumentException) { }
                DateTime until = DateTime.UtcNow.AddSeconds(60);
                while (Running(targetExe).Any())
                {
                    if (DateTime.UtcNow > until) throw new TimeoutException("The program is still in use by another process.");
                    Thread.Sleep(250);
                }
                List<string> files = ManifestFiles(plan.Staged, new UpdateInfo { version = plan.Version });
                files.Add("package-manifest.json");
                foreach (string relative in files)
                {
                    string from = SafePath(plan.Staged, relative), to = SafePath(plan.Target, relative);
                    if (File.Exists(to))
                    {
                        string saved = SafePath(backup, relative);
                        Directory.CreateDirectory(Path.GetDirectoryName(saved));
                        File.Copy(to, saved, true);
                    }
                    written.Add(relative);
                    Directory.CreateDirectory(Path.GetDirectoryName(to));
                    Retry(delegate { File.Copy(from, to, true); });
                }
                Version now = AssemblyName.GetAssemblyName(targetExe).Version;
                if (new Version(now.Major, now.Minor, now.Build).ToString() != plan.Version) throw new InvalidDataException("Installed version not confirmed.");
                storage.Log("update_applied", plan.Version);
                StartNew(plan);
                storage.Log("update_confirmed", plan.Version);
                try { InstallSupport.SyncInstalledVersion(plan.Target, plan.Version); } catch (Exception) { }
                return 0;
            }
            catch (Exception exception) { storage.Log("update_failed", exception.Message); }
            foreach (string relative in written)
            {
                try
                {
                    string to = SafePath(plan.Target, relative), saved = SafePath(backup, relative);
                    if (File.Exists(saved)) Retry(delegate { File.Copy(saved, to, true); });
                    else if (File.Exists(to)) File.Delete(to);
                }
                catch (Exception exception) { storage.Log("update_restore_failed", relative + ": " + exception.Message); }
            }
            if (written.Count > 0) storage.Log("update_restored", "previous files are back");
            try { Process.Start(Restart(plan, "--update-failed " + plan.Version)).Dispose(); }
            catch (Exception exception) { storage.Log("update_restart_failed", exception.Message); }
            return 1;
        }
    }
}
