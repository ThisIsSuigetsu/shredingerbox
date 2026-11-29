# Exercise the actual MSI and Service Control Manager on a disposable Windows CI runner.
param([Parameter(Mandatory = $true)][string]$Msi)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or (Get-Service ShredingerBoxTun -ErrorAction SilentlyContinue)) {
    throw 'This installation test needs a clean GitHub-hosted Windows runner.'
}
$package = (Resolve-Path -LiteralPath $Msi).Path
function Invoke-Installer([string]$operation) {
    $proc = Start-Process msiexec.exe -ArgumentList "$operation `"$package`" /qn /norestart" -Wait -PassThru
    if ($proc.ExitCode -ne 0) { throw "msiexec $operation returned $($proc.ExitCode)" }
}
function Read-Exactly($stream, [int]$count) {
    $bytes = [byte[]]::new($count)
    $stream.ReadExactly($bytes, 0, $count)
    return [Text.Encoding]::ASCII.GetString($bytes)
}
Invoke-Installer '/i'
try {
    $service = Get-Service ShredingerBoxTun
    if ($service.StartType -ne 'Manual' -or $service.Status -ne 'Stopped') { throw 'Unexpected service startup state' }
    $sddl = (sc.exe sdshow ShredingerBoxTun | Out-String).Trim()
    $acl = [Security.AccessControl.RawSecurityDescriptor]::new($sddl)
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
    if (!($acl.DiscretionaryAcl | Where-Object { $_.SecurityIdentifier -eq $sid -and $_.AccessMask -eq 0x14 })) {
        throw 'Missing per-user start and query permissions'
    }
    foreach ($attempt in 1..2) {
        $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
        $listener.Start()
        try {
            $client = [Guid]::NewGuid().ToString('N')
            $server = [Guid]::NewGuid().ToString('N')
            sc.exe start ShredingerBoxTun ([string]$listener.LocalEndpoint.Port) $client $server
            if ($LASTEXITCODE -ne 0) { throw 'SCM rejected the tunnel start' }
            $accept = $listener.AcceptTcpClientAsync()
            if (!$accept.Wait(15000)) { throw 'Service failed to connect to the client' }
            $peer = $accept.Result
            try {
                $stream = $peer.GetStream()
                $stream.ReadTimeout = 10000
                if ((Read-Exactly $stream 32) -cne $client) { throw 'Invalid session token' }
                $reply = [Text.Encoding]::ASCII.GetBytes($server)
                $stream.Write($reply, 0, $reply.Length)
                # Reject a non-TUN request before any network settings are changed.
                $payload = [Text.Encoding]::UTF8.GetBytes('{"settings":{"mode":"proxy"},"secret":"0123456789abcdef0123456789abcdef","port":9097}')
                $size = [BitConverter]::GetBytes([Net.IPAddress]::HostToNetworkOrder([long]$payload.Length))
                $stream.Write($size, 0, $size.Length)
                $stream.Write($payload, 0, $payload.Length)
                $reader = [IO.StreamReader]::new($stream)
                if ($reader.ReadLine() -ne 'Invalid TUN settings or controller credentials') { throw 'Unexpected service reply' }
            } finally { $peer.Dispose() }
        } finally { $listener.Stop() }
        $service.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(15))
    }
} finally { Invoke-Installer '/x' }
if (Get-Service ShredingerBoxTun -ErrorAction SilentlyContinue) { throw 'MSI left the service registered' }
