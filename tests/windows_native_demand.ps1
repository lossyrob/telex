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
    [Parameter(ParameterSetName='Native')][string]$RuntimeDll,
    [Parameter(ParameterSetName='Native')][ValidatePattern('^[a-fA-F0-9]{64}$')][string]$RuntimeSha256,
    [Parameter(ParameterSetName='Native',Mandatory)][string]$Binary,
    [Parameter(ParameterSetName='Native',Mandatory)][ValidatePattern('^[a-fA-F0-9]{64}$')][string]$Sha256
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if (!$Native -and !$JobControl) {
    'No registration. Native mode uses one temporary user task, tests loss of its owner and child, guarded adoption and concurrent attach demand, closes the requester job, checks delivery and console visibility, stops, restarts and removes the task.'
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
    if ([bool]$RuntimeDll -ne [bool]$RuntimeSha256) { throw 'Supply both runtime path and approved digest.' }
    if ($RuntimeDll) {
        $RuntimeDll = (Resolve-Path -LiteralPath $RuntimeDll).ProviderPath
        if ([IO.Path]::GetFileName($RuntimeDll) -ne 'vcruntime140.dll' -or
            (Get-FileHash -LiteralPath $RuntimeDll -Algorithm SHA256).Hash -ne $RuntimeSha256) {
            throw 'Expected the approved Microsoft x64 VCRUNTIME140.dll.'
        }
    }
}

function Copy-Runtime([string]$Directory) {
    if (!$RuntimeDll) { return }
    $target = Join-Path $Directory 'vcruntime140.dll'
    [IO.File]::Copy($RuntimeDll,$target,$false)
    if ((Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash -ne $RuntimeSha256) {
        throw 'Runtime copy differs'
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
    public static void Add(IntPtr job, IntPtr process) {
        if (!AssignProcessToJobObject(job,process)) throw new Win32Exception();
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
    # Attach may complete just before the supervisor publishes readiness.
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    do {
        $service = Invoke-Cli @('service','status')
        if ($service.authenticated -and $service.managed.supervisor_pid) { break }
        if ($deadline.Elapsed.TotalSeconds -gt 15) { throw 'Supervision not confirmed' }
        Start-Sleep -Milliseconds 100
    } while ($true)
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
    $null = $owner.Handle
    $null = $child.Handle
    $records = @(Get-ChildItem -LiteralPath (Join-Path $env:TELEX_HOME 'managed-runtime') -Directory)
    if ($records.Count -ne 1) { throw 'Expected a single private scope' }
    $scope = Get-Content -LiteralPath (Join-Path $records[0].FullName 'enrollment.json') -Raw | ConvertFrom-Json
    if ($scope.registration -cne $entry.id -or $owner.Id -ne $scope.supervisor[0] -or
        $owner.StartTime.ToFileTimeUtc() -ne $scope.supervisor[1] -or
        $child.Id -ne $scope.child.pid -or $cap.server_start_time -ne $scope.child.started -or
        $scope.child.instance -ne $daemon.instance_id -or $cap.instance_id -ne $daemon.instance_id -or
        $child.StartTime.ToFileTimeUtc() -ne $cap.server_start_time -or
        $owner.Path -ne $exe -or $child.Path -ne $exe -or
        $child.SessionId -ne $session -or $owner.SessionId -ne $session) {
        throw 'Unexpected service identity'
    }
    [pscustomobject]@{ owner=$owner; child=$child; instance=$daemon.instance_id; generation=$service.managed.generation }
}

function Stop-FixtureProcess([Diagnostics.Process]$Process) {
    # Get-ReadyOwner retained the handle and checked the published creation time.
    $current = Get-Process -Id $Process.Id
    if ($Process.HasExited -or $current.Path -ne $exe -or $current.SessionId -ne $session -or
        $current.StartTime -ne $Process.StartTime) { throw 'Fixture process identity changed' }
    Stop-Process -Id $Process.Id -Force -ErrorAction Stop
    if (!$Process.WaitForExit(5000)) { throw 'Fixture process exit unconfirmed' }
}

function Wait-TaskExit {
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    while ($folder.GetTask($taskName).GetInstances(0).Count -ne 0) {
        if ($deadline.Elapsed.TotalSeconds -gt 20) { throw "Owner exit unconfirmed; inspect $root" }
        Start-Sleep -Milliseconds 200
    }
}

function Assert-DemandDue($Previous, [bool]$SurvivingChild) {
    $state = Invoke-Cli @('service','status')
    if (!$state.activation_due -or $state.reason -ne 'activation_due' -or
        $state.authenticated -ne $SurvivingChild -or !$state.entry_verified -or
        $state.task -ne 'Enabled' -or $state.managed.desired -ne 'running' -or
        $state.managed.generation -ne $Previous.generation -or $state.managed.supervisor_pid) {
        throw 'Expected verified, eligible demand without a supervisor'
    }
    $state.managed.generation
}

function Start-Receiver {
    $member = Invoke-Cli @('--address','lab:receiver','attach','--session','receiver')
    $info = [Diagnostics.ProcessStartInfo]::new($exe,'--json --address lab:receiver wait --session receiver --timeout-ms 30000')
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $script:receiver = [Diagnostics.Process]::Start($info)
    $script:delivery = $receiver.StandardOutput.ReadToEndAsync()
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($receiver.HasExited -or $deadline.Elapsed.TotalSeconds -gt 10) { throw 'No live receiver' }
        $status = Invoke-Cli @('--address','lab:receiver','status')
        $live = @($status.live_waiters | Where-Object {
            $_.session_id -eq 'receiver' -and $_.pid -eq $receiver.Id -and $_.alive
        })
        if ($live.Count -eq 1) { return $member }
        Start-Sleep -Milliseconds 100
    } while ($true)
}

function Test-Delivery($Member) {
    if ($receiver.HasExited) { throw 'Receiver did not survive' }
    $body = [guid]::NewGuid().ToString('N')
    $null = Invoke-Cli @('--address','lab:sender','attach','--session','sender')
    $message = Invoke-Cli @('--address','lab:sender','send','--session','sender','--from','lab:sender','--to','lab:receiver','--body',$body)
    if (!$receiver.WaitForExit(10000) -or $receiver.ExitCode -ne 0 -or !$delivery.Wait(5000)) { throw 'Live wait failed' }
    $received = $delivery.Result | ConvertFrom-Json
    if ($received.id -ne $message.id -or $received.body -cne $body -or $received.delivered_to -ne 'lab:receiver' -or
        $received.lease_epoch -ne $Member.lease_epoch) {
        throw 'Fresh message did not reach the intended recipient'
    }
    $ack = Invoke-Cli @('--address','lab:receiver','ack','--session','receiver','--recipient','lab:receiver','--id',"$($message.id)")
    if ($ack.delivery_outcome -ne 'marked' -or $ack.message_id -ne $message.id -or
        $ack.lease_epoch -ne $received.lease_epoch) { throw 'No matching ACK' }
}

function Test-PortableControl($Info) {
    $privateHome = $env:TELEX_HOME
    $privateRun = $env:TELEX_RUN_DIR
    $privateConfig = $env:TELEX_CONFIG
    $env:TELEX_HOME = Join-Path $root 'control-home'
    $env:TELEX_RUN_DIR = Join-Path $root 'control-run'
    $env:TELEX_CONFIG = Join-Path $root 'control.toml'
    $handle = [IntPtr]::Zero
    $client = $null
    try {
        $client = [Diagnostics.Process]::Start($Info)
        $handle = [RequestJob]::Create($client.Handle)
        $line = $client.StandardOutput.ReadLineAsync()
        if (!$line.Wait(10000) -or $line.Result -ne 'waiting' -or ![RequestJob]::Contains($handle,$client.Handle)) {
            throw 'Portable requester did not enter the job'
        }
        $client.StandardInput.WriteLine('portable')
        $line = $client.StandardOutput.ReadLineAsync()
        if (!$line.Wait(30000) -or !$line.Result -or $client.HasExited) { throw 'Portable attach failed' }
        $caps = @(Get-ChildItem -LiteralPath $env:TELEX_RUN_DIR -Filter 'daemon-*.cap' -File)
        if ($caps.Count -ne 1) { throw 'Expected one portable capability publication' }
        $cap = Get-Content -LiteralPath $caps[0].FullName -Raw | ConvertFrom-Json
        $daemon = Get-Process -Id $cap.server_pid
        $null = $daemon.Handle
        if ($daemon.Path -ne $exe -or $daemon.SessionId -ne $session -or
            $daemon.StartTime.ToFileTimeUtc() -ne $cap.server_start_time -or
            $cap.instance_id -ne $line.Result -or ![RequestJob]::Contains($handle,$daemon.Handle)) {
            throw 'Portable containment unproven; do not infer requester-loss behavior'
        }
        [RequestJob]::Close($handle)
        $handle = [IntPtr]::Zero
        if (!$client.WaitForExit(5000) -or !$daemon.WaitForExit(5000)) { throw 'Portable job closure not confirmed' }
        Write-Host 'Portable control: verified requester and daemon were in the same job and both exited.'
    } catch {
        $script:createdRoot = $false
        Write-Warning "Portable control inconclusive; retain $root for inspection."
        throw
    } finally {
        if ($handle -ne [IntPtr]::Zero) { [RequestJob]::Close($handle) }
        if ($client -and !$client.WaitForExit(5000)) { $client.Kill(); $client.WaitForExit() }
        $env:TELEX_HOME = $privateHome
        $env:TELEX_RUN_DIR = $privateRun
        $env:TELEX_CONFIG = $privateConfig
    }
}

# Hold the requester at a stdin gate until it is inside the job. Only the
# observer owns a job handle. No task action inherits a handle or payload.
$actor = @'
$ErrorActionPreference='Stop'
[Console]::WriteLine('waiting')
$role = [Console]::ReadLine()
if ($role -eq 'control') {
    [Console]::WriteLine('control')
} else {
    $result = & $env:TELEX_FIXTURE_CLI --json --address "lab:$role" attach --session $role
    if ($LASTEXITCODE -ne 0) { exit 1 }
    $reply = $result | ConvertFrom-Json
    if ($reply.session_id -ne $role -or $reply.address -ne "lab:$role") { exit 1 }
    [Console]::WriteLine($reply.owner_instance_id)
}
Start-Sleep -Seconds 120
'@
function New-RequesterInfo {
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = (Get-Process -Id $PID).Path
    $info.Arguments = '-NoProfile -NonInteractive -EncodedCommand ' + [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($actor))
    $info.UseShellExecute = $false
    $info.RedirectStandardInput = $true
    $info.RedirectStandardOutput = $true
    $info.CreateNoWindow = $true
    $info
}
$root = $null
$createdRoot = $false
$requesters = @()
$receiver = $null
$job = [IntPtr]::Zero
$registrationAttempted = $false
$taskName = $null
try {
    if ($Native) {
        $root = Join-Path $env:LOCALAPPDATA ('telex-demand-' + [guid]::NewGuid().ToString('N'))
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
        Copy-Runtime $root
        $version = (Invoke-Cli @('version')).version
        if ($version.package_version -notmatch '^\d+\.\d+\.\d+(-[a-zA-Z0-9.-]+)?$') { throw 'Invalid package version' }
        $tag = 'v' + $version.package_version
        $null = Invoke-Cli @('upgrade','--from',$exe,'--version',$tag,'--root',$env:TELEX_INSTALL_ROOT)
        $exe = Join-Path $env:TELEX_INSTALL_ROOT "versions\$tag\telex.exe"
        Copy-Runtime (Split-Path -Parent $exe)
        Copy-Runtime (Join-Path $env:TELEX_INSTALL_ROOT 'bin')
        if ((Get-FileHash -LiteralPath $exe).Hash -ne $Sha256) { throw 'Installed copy differs' }
        $env:TELEX_FIXTURE_CLI = $exe
        $preview = Invoke-Cli @('service','preview')
        if ($preview.activation -ne 'on_demand' -or $preview.executable -ne $exe) { throw 'Unexpected action' }
        Write-Host "Temporary scope: $root"
        Test-PortableControl (New-RequesterInfo)
        try {
            $null = Invoke-Cli @('service','install','--experimental-windows')
        } finally {
            $registrationAttempted = Test-Path -LiteralPath (Join-Path $env:TELEX_INSTALL_ROOT 'managed-entry.json')
        }
        $entry = Get-Content -LiteralPath (Join-Path $env:TELEX_INSTALL_ROOT 'managed-entry.json') -Raw | ConvertFrom-Json
        if ($entry.id -notmatch '^[0-9a-f]{64}$') { throw 'Unexpected task identity' }
        $taskName = "Telex-$($entry.id)"
        Write-Host "Temporary task: $taskName"
        $scheduler = New-Object -ComObject Schedule.Service
        $scheduler.Connect()
        $folder = $scheduler.GetFolder('\')
        $initial = Invoke-Cli @('service','status')
        if ($initial.task -ne 'Disabled' -or $initial.authenticated) { throw 'Expected disabled enrollment' }
        $null = Invoke-Cli @('service','enable')
        $first = Get-ReadyOwner
        Stop-FixtureProcess $first.owner
        Wait-TaskExit
        $generation = Assert-DemandDue $first $true
        $null = Invoke-Cli @('service','start','--expect-generation',"$generation")
        $adopted = Get-ReadyOwner
        if ($first.child.HasExited -or $adopted.instance -ne $first.instance -or
            $adopted.child.Id -ne $first.child.Id -or $adopted.generation -ne $generation) {
            throw 'Guarded recovery failed to adopt the original child'
        }
        Stop-FixtureProcess $adopted.owner
        Wait-TaskExit
        Stop-FixtureProcess $adopted.child
        $null = Assert-DemandDue $adopted $false
    }
    $info = New-RequesterInfo
    foreach ($index in 1,2) {
        $requester = [Diagnostics.Process]::Start($info)
        $requesters += $requester
        if ($index -eq 1) { $job = [RequestJob]::Create($requester.Handle) }
        else { [RequestJob]::Add($job,$requester.Handle) }
        if (![RequestJob]::Contains($job,$requester.Handle)) { throw 'Requester escaped the fixture job' }
        $line = $requester.StandardOutput.ReadLineAsync()
        if (!$line.Wait(10000) -or $line.Result -ne 'waiting') { throw 'Requester failed to reach gate' }
    }
    for ($index=0; $index -lt $requesters.Count; $index++) {
        $requesters[$index].StandardInput.WriteLine($(if ($Native) {"request$index"} else {'control'}))
    }
    $instances = foreach ($requester in $requesters) {
        $line = $requester.StandardOutput.ReadLineAsync()
        if (!$line.Wait(30000) -or !$line.Result -or $requester.HasExited) { throw 'Requester failed' }
        $line.Result
    }
    if ($Native) {
        $before = Get-ReadyOwner
        if ($before.instance -eq $adopted.instance -or $before.generation -ne $generation -or
            $instances[0] -ne $before.instance -or $instances[1] -ne $before.instance -or
            $folder.GetTask($taskName).GetInstances(0).Count -ne 1 -or
            [RequestJob]::Contains($job,$before.owner.Handle) -or [RequestJob]::Contains($job,$before.child.Handle)) {
            throw 'Concurrent attaches did not share an independent supervised instance'
        }
        # One caller may have reused the other's already-published peer.
        Write-Host 'Two attach replies agree. Native demand contention: inconclusive (Run overlap not measured).'
        $member = Start-Receiver
        if ($member.owner_instance_id -ne $before.instance -or [RequestJob]::Contains($job,$receiver.Handle)) {
            throw 'Receiver is not independently attending the same owner'
        }
    }
    [RequestJob]::Close($job)
    $job = [IntPtr]::Zero
    foreach ($requester in $requesters) {
        if (!$requester.WaitForExit(5000)) { throw 'Requester survived job close' }
    }
    if (!$Native) { 'Both requester job controls passed. No Telex execution or task registration.'; return }
    Start-Sleep -Seconds 2
    if ($before.owner.HasExited -or $before.child.HasExited -or (Get-ReadyOwner).instance -ne $before.instance) {
        throw 'Instance did not survive requester job closure'
    }
    Test-Delivery $member
    $after = Get-ReadyOwner
    if ($before.owner.HasExited -or $before.child.HasExited -or $after.instance -ne $before.instance -or
        $after.owner.Id -ne $before.owner.Id -or $after.child.Id -ne $before.child.Id) {
        throw 'Independent delivery did not use the same owner and child'
    }
    if ((Read-Host 'Did a new persistent Telex console appear? Type no only if you observed none') -cne 'no') {
        throw 'Visible console or inconclusive visual check'
    }
    $null = Invoke-Cli @('service','stop')
    $refused = Invoke-Cli @('--address','lab:receiver','attach','--session','receiver') 1
    if ($refused.reason -ne 'desired_stopped') { throw 'Demand overrode stop' }
    $stale = Invoke-Cli @('service','start','--expect-generation',"$generation") 1
    if ($stale.reason -ne 'desired_stopped') { throw 'Stale agent overrode stop' }
    # Only this explicit final operator control reverses fixture withdrawal.
    $null = Invoke-Cli @('service','start')
    if ((Get-ReadyOwner).instance -eq $before.instance) { throw 'Expected a new instance after restart' }
    Test-Delivery (Start-Receiver)
} finally {
    if ($job -ne [IntPtr]::Zero) { [RequestJob]::Close($job) }
    if ($receiver -and !$receiver.HasExited) { $receiver.Kill(); $receiver.WaitForExit() }
    foreach ($requester in $requesters) {
        if (!$requester.WaitForExit(5000)) { $requester.Kill(); $requester.WaitForExit() }
    }
    if ($registrationAttempted) {
        # Failure leaves the isolated root for verified operator cleanup.
        $null = Invoke-Cli @('service','disable')
        if (!$taskName) { throw "Unconfirmed task identity; inspect $root" }
        Wait-TaskExit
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
