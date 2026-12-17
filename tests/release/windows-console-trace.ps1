# Disposable GitHub-hosted Windows lab only. No WMI persistence, elevation or policy changes.
param([Parameter(Mandatory=$true)][string]$Directory, [Parameter(Mandatory=$true)][int]$SessionId)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') { throw 'Isolated hosted runner required' }
Add-Type -ReferencedAssemblies 'System.Management.dll','System.dll' -TypeDefinition @'
using System;
using System.IO;
using System.Management;
using System.Globalization;
using System.Threading;
public sealed class TPTrace : IDisposable {
    readonly object gate = new object();
    readonly string path;
    readonly ManagementEventWatcher start, stop;
    int rows; bool stopping; bool failed;
    public TPTrace(string directory, int session) {
        path = Path.Combine(directory,"process-events.ndjson");
        File.WriteAllText(path, "");
        var scope = new ManagementScope(@"\\.\root\cimv2");
        scope.Connect();
        start = new ManagementEventWatcher(scope, new WqlEventQuery("SELECT * FROM Win32_ProcessStartTrace WHERE SessionID="+session));
        stop = new ManagementEventWatcher(scope, new WqlEventQuery("SELECT * FROM Win32_ProcessStopTrace WHERE SessionID="+session));
        start.EventArrived += (s,e) => Capture("start",e.NewEvent);
        stop.EventArrived += (s,e) => Capture("stop",e.NewEvent);
        start.Stopped += OnStopped; stop.Stopped += OnStopped;
        try { start.Start(); stop.Start(); } catch { Dispose(); throw; }
    }
    void OnStopped(object s, StoppedEventArgs e) { lock(gate) { if(!stopping) failed=true; } }
    void Capture(string kind, ManagementBaseObject row) {
        lock(gate) {
            if(stopping) return;
            try {
                if(++rows > 8192) { failed=true; return; }
                string name=Convert.ToString(row["ProcessName"]).ToLowerInvariant();
                switch(name) {
                    case "conhost.exe": case "openconsole.exe": case "windowsterminal.exe":
                    case "cmd.exe": case "powershell.exe": case "pwsh.exe": case "python.exe":
                    case "pythonw.exe": case "tetherd-agentw.exe": break;
                    default: name="other"; break;
                }
                // Only numeric lineage and an allowlisted basename; no command lines, SIDs, paths or titles.
                uint pid=Convert.ToUInt32(row["ProcessID"]), ppid=Convert.ToUInt32(row["ParentProcessID"]), session=Convert.ToUInt32(row["SessionID"]);
                ulong ft=Convert.ToUInt64(row["TIME_CREATED"],CultureInfo.InvariantCulture);
                File.AppendAllText(path, String.Format(CultureInfo.InvariantCulture,
                    "{{\"kind\":\"{0}\",\"pid\":{1},\"ppid\":{2},\"session\":{3},\"event_ft\":{4},\"image\":\"{5}\"}}\n",kind,pid,ppid,session,ft,name));
            } catch { failed=true; }
        }
    }
    public bool Healthy { get { lock(gate) return !failed; } }
    public void Dispose() {
        lock(gate) { stopping=true; }
        try { start.Stop(); } finally { stop.Stop(); start.Dispose(); stop.Dispose(); }
    }
}
'@
$trace = [TPTrace]::new($Directory,$SessionId)
try {
    [IO.File]::WriteAllText((Join-Path $Directory 'trace-ready'), 'ready')
    $deadline = [DateTime]::UtcNow.AddMinutes(4)
    while (!(Test-Path (Join-Path $Directory 'trace-stop'))) {
        if (!$trace.Healthy -or [DateTime]::UtcNow -ge $deadline) { throw 'Trace failed or expired' }
        Start-Sleep -Milliseconds 50
    }
    # Drain asynchronous delivery before stopping both subscriptions.
    Start-Sleep -Milliseconds 750
    if (!$trace.Healthy) { throw 'Trace incomplete' }
} finally { $trace.Dispose() }
[IO.File]::WriteAllText((Join-Path $Directory 'trace-complete'), 'complete')
