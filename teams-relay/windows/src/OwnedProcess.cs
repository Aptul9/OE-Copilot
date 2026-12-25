using System;
using System.Diagnostics;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Threading;

namespace TeamsRelayWindows
{
    // A process that cannot outlive this app: it and everything it starts sit in a job that ends with its last handle
    public sealed class OwnedProcess : IDisposable
    {
        [StructLayout(LayoutKind.Sequential)] struct BasicLimits { public long ProcessTime, JobTime; public uint Flags; public UIntPtr MinWorkingSet, MaxWorkingSet; public uint ActiveProcesses; public UIntPtr Affinity; public uint Priority, Scheduling; }
        [StructLayout(LayoutKind.Sequential)] struct Counters { public ulong ReadOperations, WriteOperations, OtherOperations, ReadBytes, WriteBytes, OtherBytes; }
        [StructLayout(LayoutKind.Sequential)] struct Limits { public BasicLimits Basic; public Counters Io; public UIntPtr ProcessMemory, JobMemory, PeakProcessMemory, PeakJobMemory; }
        [StructLayout(LayoutKind.Sequential)] struct Accounting { public long UserTime, KernelTime, PeriodUserTime, PeriodKernelTime; public uint PageFaults, Processes, Active, Terminated; }
        [DllImport("kernel32.dll")] static extern bool QueryInformationJobObject(IntPtr job, int kind, out Accounting facts, uint length, IntPtr returned);
        [DllImport("kernel32.dll")] static extern bool TerminateJobObject(IntPtr job, uint code);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern IntPtr CreateJobObject(IntPtr attributes, string name);
        [DllImport("kernel32.dll")] static extern bool SetInformationJobObject(IntPtr job, int kind, ref Limits limits, uint length);
        [DllImport("kernel32.dll")] static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
        [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
        [DllImport("kernel32.dll")] static extern bool AttachConsole(int pid);
        [DllImport("kernel32.dll")] static extern bool FreeConsole();
        [DllImport("kernel32.dll")] static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
        [DllImport("kernel32.dll")] static extern bool GenerateConsoleCtrlEvent(int signal, int group);

        IntPtr job;
        public Process Process { get; private set; }

        public OwnedProcess(ProcessStartInfo start, Action<string> output)
        {
            job = CreateJobObject(IntPtr.Zero, null);
            var limits = new Limits { Basic = new BasicLimits { Flags = 0x2000 } };
            if (job == IntPtr.Zero || !SetInformationJobObject(job, 9, ref limits, (uint)Marshal.SizeOf(typeof(Limits)))) { Dispose(); throw new InvalidOperationException("The job for the relay could not be created."); }
            // Ctrl+C ignored is inherited: a relay started that way could not be asked to stop
            SetConsoleCtrlHandler(IntPtr.Zero, false);
            var process = new Process { StartInfo = start };
            DataReceivedEventHandler line = delegate(object sender, DataReceivedEventArgs received) { if (received.Data != null) output(received.Data); };
            process.OutputDataReceived += line;
            process.ErrorDataReceived += line;
            try { process.Start(); }
            catch (Exception) { process.Dispose(); Dispose(); throw; }
            Process = process;
            if (!AssignProcessToJobObject(job, process.Handle)) { process.Kill(); Dispose(); throw new InvalidOperationException("The relay could not be put in its job."); }
            process.BeginOutputReadLine();
            process.BeginErrorReadLine();
        }

        // Asks it to stop as Ctrl+C in a terminal does, so that the relay closes its browser and writes the profile out;
        // whatever is left after the wait ends with the job
        public bool Stop(TimeSpan wait)
        {
            bool clean = Process.HasExited;
            if (!clean)
            {
                var ask = new ProcessStartInfo { FileName = Assembly.GetExecutingAssembly().Location, Arguments = "--send-stop " + Process.Id, UseShellExecute = false, CreateNoWindow = true };
                using (Process helper = Process.Start(ask)) helper.WaitForExit(5000);
                clean = Process.WaitForExit((int)wait.TotalMilliseconds);
            }
            End(clean ? Leaving : TimeSpan.Zero);
            return clean;
        }

        // The browser ends a little after the process that closed it, still writing the profile with the sign-in in it: it gets
        // this long before the job ends it
        public static readonly TimeSpan Leaving = TimeSpan.FromSeconds(5);

        bool Empty(TimeSpan wait)
        {
            for (DateTime until = DateTime.UtcNow + wait; ; Thread.Sleep(50))
            {
                Accounting facts;
                if (!QueryInformationJobObject(job, 1, out facts, (uint)Marshal.SizeOf(typeof(Accounting)), IntPtr.Zero) || facts.Active == 0) return true;
                if (DateTime.UtcNow > until) return false;
            }
        }

        // Nothing it started is left when this returns
        public void End(TimeSpan leaving)
        {
            if (job != IntPtr.Zero && !Empty(leaving)) { TerminateJobObject(job, 1); Empty(Leaving); }
            Dispose();
        }

        // Helper mode, in a process of its own: only one console can be attached at a time, and Ctrl+C reaches the sender too
        public static int SendStop(int pid)
        {
            FreeConsole();
            if (!AttachConsole(pid)) return 1;
            SetConsoleCtrlHandler(IntPtr.Zero, true);
            bool sent = GenerateConsoleCtrlEvent(0, 0);
            Thread.Sleep(200);
            FreeConsole();
            return sent ? 0 : 1;
        }

        public void Dispose()
        {
            IntPtr current = Interlocked.Exchange(ref job, IntPtr.Zero);
            if (current != IntPtr.Zero) CloseHandle(current);
        }
    }
}
