using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Threading;

namespace TeamsRelayWindows
{
    // The program files and the relay folder change together: the new ones are first put beside the current ones, then every
    // one is renamed into place, the relay first and the executable last. Undo renames the previous ones back.
    public sealed class FileSwap
    {
        const string New = ".new", Old = ".old";
        readonly string target;
        readonly List<string> names, touched = new List<string>();

        // names: files and folders at the top of the package
        public FileSwap(string target, IEnumerable<string> names)
        {
            this.target = target;
            this.names = names.Distinct().OrderBy(name => name == RelayPackage.FolderName ? 0 : name == Updater.ExecutableName ? 2 : 1).ToList();
        }

        string At(string name, string suffix) { return Path.Combine(target, name + suffix); }

        // Antivirus and indexers hold a file for a moment after it was written or run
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

        static void Remove(string path)
        {
            if (Directory.Exists(path)) Directory.Delete(path, true);
            else File.Delete(path);
        }

        static void CopyFolder(string from, string to)
        {
            Directory.CreateDirectory(to);
            foreach (string file in Directory.GetFiles(from)) File.Copy(file, Path.Combine(to, Path.GetFileName(file)));
            foreach (string folder in Directory.GetDirectories(from)) CopyFolder(folder, Path.Combine(to, Path.GetFileName(folder)));
        }

        // The slow part, with nothing in use changed yet
        public void Stage(string staged)
        {
            foreach (string name in names)
            {
                string from = Path.Combine(staged, name), to = At(name, New);
                Retry(delegate { Remove(to); });
                if (Directory.Exists(from)) CopyFolder(from, to);
                else File.Copy(from, to);
            }
        }

        public void Run()
        {
            foreach (string name in names)
            {
                string current = At(name, ""), incoming = At(name, New), previous = At(name, Old);
                Retry(delegate { Remove(previous); });
                touched.Add(name);
                if (Directory.Exists(incoming))
                {
                    if (Directory.Exists(current)) Retry(delegate { Directory.Move(current, previous); });
                    Retry(delegate { Directory.Move(incoming, current); });
                }
                else if (File.Exists(current)) Retry(delegate { File.Replace(incoming, current, previous); });
                else Retry(delegate { File.Move(incoming, current); });
            }
        }

        public void Undo()
        {
            foreach (string name in Enumerable.Reverse(touched))
            {
                string current = At(name, ""), incoming = At(name, New), previous = At(name, Old);
                if (Directory.Exists(previous))
                {
                    if (Directory.Exists(current)) Retry(delegate { Directory.Move(current, incoming); });
                    Retry(delegate { Directory.Move(previous, current); });
                }
                else if (File.Exists(previous)) Retry(delegate { if (File.Exists(current)) File.Replace(previous, current, null); else File.Move(previous, current); });
                // no previous one and nothing waiting: it came with the new version
                else if (!Directory.Exists(incoming) && !File.Exists(incoming)) Retry(delegate { Remove(current); });
            }
            touched.Clear();
        }

        // What a finished swap leaves; whatever is still in use stays for the next time
        public static void Clean(string target)
        {
            foreach (string path in Directory.GetFileSystemEntries(target, "*" + New).Concat(Directory.GetFileSystemEntries(target, "*" + Old)).ToList())
            {
                try { Remove(path); } catch (IOException) { } catch (UnauthorizedAccessException) { }
            }
        }

        // A swap cut short by a power failure leaves the relay of one version and the executable of another: the relay of this
        // version is still beside it. True when it was put back.
        public static bool Heal(string target, string version)
        {
            string current = Path.Combine(target, RelayPackage.FolderName);
            string found = RelayPackage.VersionOf(current);
            if (found == version || found.Length == 0 && Directory.Exists(current)) return false;
            foreach (string beside in new[] { current + Old, current + New })
            {
                if (RelayPackage.VersionOf(beside) != version) continue;
                if (Directory.Exists(current)) { string aside = current + ".other" + New; Remove(aside); Directory.Move(current, aside); }
                Directory.Move(beside, current);
                return true;
            }
            return false;
        }
    }
}
