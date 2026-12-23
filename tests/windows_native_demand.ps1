#Requires -Version 5.1
<#
Run in a fresh Windows PowerShell process. No arguments: plan only.
-JobControl exercises only a disposable requester process and its job.
-Native is for an authorized disposable interactive desktop, never a dev box.
#>
[CmdletBinding(DefaultParameterSetName='Plan')]
param(
    [Parameter(ParameterSetName='Control')][switch]$JobControl,
    [Parameter(ParameterSetName='Native',Mandatory)][switch]$Native,
    [Parameter(ParameterSetName='Native',Mandatory)][string]$Computer,
    [Parameter(ParameterSetName='Native',Mandatory)][string]$UserSid,
    [Parameter(ParameterSetName='Native',Mandatory)][string]$Binary,
    [Parameter(ParameterSetName='Native',Mandatory)][ValidatePattern('^[a-fA-F0-9]{64}$')][string]$Sha256
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if (!$Native -and !$JobControl) {
    'No registration. Native mode installs a private copy, enables one demand-only user task, closes the requester job, checks delivery and visible-console behavior, stops, restarts and removes the task.'
    return
}
$argv = [Environment]::GetCommandLineArgs()
$fileFlag = [Array]::FindIndex([string[]]$argv, [Predicate[string]]{param($word) $word -eq '-File'})
if ($MyInvocation.InvocationName -eq '.' -or ![Environment]::Is64BitProcess -or
    $fileFlag -lt 0 -or $fileFlag + 1 -ge $argv.Length -or
    (Resolve-Path -LiteralPath $argv[$fileFlag+1]).ProviderPath -ne $PSCommandPath) {
    throw 'Run with -File in a separate 64-bit PowerShell process.'
}
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$session = [Diagnostics.Process]::GetCurrentProcess().SessionId
if ($Native) {
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if ($Computer -ne [Environment]::MachineName -or $identity.User.Value -cne $UserSid -or
        !$identity.IsAuthenticated -or $identity.IsSystem -or ![Environment]::UserInteractive -or
        $session -eq 0 -or
        $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Expected the named disposable desktop and non-elevated signed-in user.'
    }
    if (Get-Process -Name telex,telex-watcher -ErrorAction SilentlyContinue) {
        throw 'Use an isolated desktop with no Telex processes.'
    }
    $Binary = (Resolve-Path -LiteralPath $Binary).ProviderPath
    if ([IO.Path]::GetFileName($Binary) -ne 'telex.exe' -or
        (Get-FileHash -LiteralPath $Binary -Algorithm SHA256).Hash -ne $Sha256) {
        throw 'Provide the pinned standalone telex.exe.'
    }
}

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
public static class RequestJob {
    [StructLayout(LayoutKind.Sequential)]
    struct Limits {
        public long processTime, jobTime;
        public uint flags;
        public UIntPtr minWS, maxWS;
        public uint active;
        public UIntPtr affinity;
        public uint priority, scheduling;
        public ulong readOps, writeOps, otherOps, readBytes, writeBytes, otherBytes;
        public UIntPtr processMemory, jobMemory, peakProcess, peakJob;
    }
    [DllImport("kernel32", SetLastError=true)] static extern IntPtr CreateJobObject(IntPtr sa,string name);
    [DllImport("kernel32", SetLastError=true)] static extern bool SetInformationJobObject(IntPtr job,int kind,ref Limits limits,int size);
    [DllImport("kernel32", SetLastError=true)] static extern bool AssignProcessToJobObject(IntPtr job,IntPtr process);
    [DllImport("kernel32", SetLastError=true)] static extern bool IsProcessInJob(IntPtr process,IntPtr job,out bool inside);
    [DllImport("kernel32", SetLastError=true)] static extern bool CloseHandle(IntPtr handle);
    public static IntPtr Create(IntPtr process) {
        var job = CreateJobObject(IntPtr.Zero,null);
        if (job == IntPtr.Zero) throw new Win32Exception();
        var limits = new Limits { flags=0x2000 }; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        if (!SetInformationJobObject(job,9,ref limits,Marshal.SizeOf(limits)) ||
            !AssignProcessToJobObject(job,process)) {
            var error = new Win32Exception(); CloseHandle(job); throw error;
        }
        return job;
    }
    public static bool Contains(IntPtr job, IntPtr process) {
        bool inside;
        if (!IsProcessInJob(process,job,out inside)) throw new Win32Exception();
        return inside;
    }
    public static void Close(IntPtr job) { if (!CloseHandle(job)) throw new Win32Exception(); }
}
'@

function Invoke-Cli([string[]]$Arguments, [int]$Expected = 0) {
    $reply = & $exe --json @Arguments
    if ($LASTEXITCODE -ne $Expected) { throw "Unexpected CLI exit $LASTEXITCODE for $($Arguments[0])" }
    $reply | ConvertFrom-Json
}

function Get-ReadyOwner {
    $service = Invoke-Cli @('service','status')
    $daemon = Invoke-Cli @('daemon','status')
    if (!$service.authenticated -or !$service.entry_verified -or
        $service.task -ne 'Enabled' -or $service.managed.desired -ne 'running' -or
        !$daemon.instance_id -or $daemon.managed.supervisor_pid -ne $service.managed.supervisor_pid) {
        throw 'No verified supervised instance'
    }
    $caps = @(Get-ChildItem -LiteralPath $env:TELEX_RUN_DIR -Filter 'daemon-*.cap' -File)
    if ($caps.Count -ne 1) { throw 'Expected one capability publication' }
    $cap = Get-Content -LiteralPath $caps[0].FullName -Raw | ConvertFrom-Json
    $owner = Get-Process -Id $service.managed.supervisor_pid
    $child = Get-Process -Id $cap.server_pid
    if ($cap.instance_id -ne $daemon.instance_id -or
        $child.StartTime.ToFileTimeUtc() -ne $cap.server_start_time -or
        $owner.Path -ne $exe -or $child.Path -ne $exe -or
        $child.SessionId -ne $session -or $owner.SessionId -ne $session) {
        throw 'Unexpected service identity'
    }
    [pscustomobject]@{ owner=$owner; child=$child; instance=$daemon.instance_id }
}

function Test-Delivery {
    $body = [guid]::NewGuid().ToString('N')
    foreach ($role in 'sender','receiver') {
        $null = Invoke-Cli @('--address',"lab:$role",'attach','--session',$role)
    }
    $message = Invoke-Cli @('--address','lab:sender','send','--session','sender','--from','lab:sender','--to','lab:receiver','--body',$body)
    $received = Invoke-Cli @('--address','lab:receiver','wait','--session','receiver','--timeout-ms','5000')
    if ($received.id -ne $message.id -or $received.body -cne $body -or $received.delivered_to -ne 'lab:receiver') {
        throw 'Fresh message did not reach the intended recipient'
    }
    $ack = Invoke-Cli @('--address','lab:receiver','ack','--session','receiver','--recipient','lab:receiver','--id',"$($message.id)")
    if ($ack.delivery_outcome -ne 'marked' -or $ack.message_id -ne $message.id -or
        $ack.lease_epoch -ne $received.lease_epoch) { throw 'No matching ACK' }
}

# Hold the requester at a stdin gate until it is inside the job. Only the
# observer owns a job handle. No task action inherits a handle or payload.
$actor = @'
$ErrorActionPreference='Stop'
if ([Console]::ReadLine() -eq 'enable') {
    & $env:TELEX_FIXTURE_CLI --json service enable | Out-Null
    if ($LASTEXITCODE -ne 0) { exit 1 }
}
[Console]::WriteLine('ready')
Start-Sleep -Seconds 120
'@
$root = $null
$createdRoot = $false
$requester = $null
$job = [IntPtr]::Zero
$registrationAttempted = $false
$taskName = $null
try {
    if ($Native) {
        $root = Join-Path ([IO.Path]::GetPathRoot($env:LOCALAPPDATA)) ('telex-demand-' + [guid]::NewGuid().ToString('N'))
        if (Test-Path -LiteralPath $root) { throw 'Fixture collision' }
        $acl = [Security.AccessControl.DirectorySecurity]::new()
        $acl.SetOwner($identity.User)
        $acl.SetAccessRuleProtection($true,$false)
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            $identity.User,'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
        if ($PSVersionTable.PSEdition -eq 'Desktop') {
            $null = [IO.Directory]::CreateDirectory($root,$acl)
        } else {
            $null = [IO.FileSystemAclExtensions]::CreateDirectory($acl,$root)
        }
        $createdRoot = $true
        foreach ($key in [Environment]::GetEnvironmentVariables().Keys) {
            if ($key -match '^(TELEX_|COPILOT_)') { [Environment]::SetEnvironmentVariable($key,$null,'Process') }
        }
        $env:TELEX_HOME = Join-Path $root 'home'
        $env:TELEX_CONFIG = Join-Path $root 'config.toml'
        $env:TELEX_RUN_DIR = Join-Path $root 'run'
        $env:TELEX_INSTALL_ROOT = Join-Path $root 'install'
        $env:PATH = (Join-Path $env:TELEX_INSTALL_ROOT 'bin') + ';' + $env:PATH
        $exe = Join-Path $root 'telex.exe'
        Copy-Item -LiteralPath $Binary -Destination $exe
        if ((Get-FileHash -LiteralPath $exe).Hash -ne $Sha256) { throw 'Staged copy differs' }
        $null = Invoke-Cli @('upgrade','--from',$exe,'--version','fixture','--root',$env:TELEX_INSTALL_ROOT)
        $exe = Join-Path $env:TELEX_INSTALL_ROOT 'versions\fixture\telex.exe'
        if ((Get-FileHash -LiteralPath $exe).Hash -ne $Sha256) { throw 'Installed copy differs' }
        $env:TELEX_FIXTURE_CLI = $exe
        $preview = Invoke-Cli @('service','preview')
        if ($preview.activation -ne 'on_demand' -or $preview.executable -ne $exe) { throw 'Unexpected action' }
        Write-Host "Temporary scope: $root"
        try {
            $null = Invoke-Cli @('service','install')
        } finally {
            $registrationAttempted = Test-Path -LiteralPath (Join-Path $env:TELEX_INSTALL_ROOT 'managed-entry.json')
        }
        $entry = Get-Content -LiteralPath (Join-Path $env:TELEX_INSTALL_ROOT 'managed-entry.json') -Raw | ConvertFrom-Json
        if ($entry.id -notmatch '^[0-9a-f]{64}$') { throw 'Unexpected task identity' }
        $taskName = "Telex-$($entry.id)"
        Write-Host "Temporary task: $taskName"
        $initial = Invoke-Cli @('service','status')
        if ($initial.task -ne 'Disabled' -or $initial.authenticated) { throw 'Expected disabled enrollment' }
    }
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = (Get-Process -Id $PID).Path
    $info.Arguments = '-NoProfile -NonInteractive -EncodedCommand ' + [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($actor))
    $info.UseShellExecute = $false
    $info.RedirectStandardInput = $true
    $info.RedirectStandardOutput = $true
    $info.CreateNoWindow = $true
    $requester = [Diagnostics.Process]::Start($info)
    $job = [RequestJob]::Create($requester.Handle)
    if (![RequestJob]::Contains($job,$requester.Handle)) { throw 'Requester escaped the fixture job' }
    $requester.StandardInput.WriteLine($(if ($Native) {'enable'} else {'control'}))
    $line = $requester.StandardOutput.ReadLineAsync()
    if (!$line.Wait(30000) -or $line.Result -ne 'ready' -or $requester.HasExited) { throw 'Requester failed' }
    if ($Native) {
        $before = Get-ReadyOwner
        if ([RequestJob]::Contains($job,$before.owner.Handle) -or [RequestJob]::Contains($job,$before.child.Handle)) {
            throw 'Service still belongs to the requester job'
        }
    }
    [RequestJob]::Close($job)
    $job = [IntPtr]::Zero
    if (!$requester.WaitForExit(5000)) { throw 'Requester survived job close' }
    if (!$Native) { 'Requester job control passed. No Telex execution or task registration.'; return }
    Start-Sleep -Seconds 2
    if ($before.owner.HasExited -or $before.child.HasExited -or (Get-ReadyOwner).instance -ne $before.instance) {
        throw 'Instance did not survive requester job closure'
    }
    Test-Delivery
    if ((Read-Host 'Did a new persistent Telex console appear? Type no only if you observed none') -cne 'no') {
        throw 'Visible console or inconclusive visual check'
    }
    $null = Invoke-Cli @('service','stop')
    $refused = Invoke-Cli @('--address','lab:receiver','attach','--session','receiver') 1
    if ($refused.reason -ne 'desired_stopped') { throw 'Demand overrode stop' }
    $null = Invoke-Cli @('service','start')
    if ((Get-ReadyOwner).instance -eq $before.instance) { throw 'Expected a new instance after restart' }
    Test-Delivery
} finally {
    if ($job -ne [IntPtr]::Zero) { [RequestJob]::Close($job) }
    if ($requester -and !$requester.WaitForExit(5000)) { $requester.Kill(); $requester.WaitForExit() }
    if ($registrationAttempted) {
        # Failure leaves the isolated root for verified operator cleanup.
        $null = Invoke-Cli @('service','disable')
        if (!$taskName) { throw "Unconfirmed task identity; inspect $root" }
        $scheduler = New-Object -ComObject Schedule.Service
        $scheduler.Connect()
        $folder = $scheduler.GetFolder('\')
        $deadline = [Diagnostics.Stopwatch]::StartNew()
        while ($folder.GetTask($taskName).GetInstances(0).Count -ne 0) {
            if ($deadline.Elapsed.TotalSeconds -gt 20) { throw "Owner exit unconfirmed; inspect $root" }
            Start-Sleep -Milliseconds 200
        }
        $null = Invoke-Cli @('service','remove','--restore-portable')
        if ($folder.GetTasks(1) | Where-Object Name -eq $taskName) {
            throw 'Task removal not confirmed'
        }
    }
    if ($createdRoot) {
        $fixture = Get-Item -LiteralPath $root
        if ($fixture.FullName -ne $root -or $fixture.Name -notmatch '^telex-demand-[0-9a-f]{32}$' -or
            $fixture.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw 'Refusing redirected cleanup'
        }
        Remove-Item -LiteralPath $fixture.FullName -Recurse -Force
    }
}
'Native demand, job closure, no persistent console, delivery, stop, restart and removal passed.'
