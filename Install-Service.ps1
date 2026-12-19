# Installs (or updates) the Discord Agent Bridge Windows service "AgentBridge", running as YOUR account
# (you type its password once; a Windows Hello PIN is not it). The account matters: the Claude and agy CLIs
# keep their sign-ins in your profile.
#
#   .\Install-Service.ps1              build (release), install / update, start
#   .\Install-Service.ps1 -Uninstall   stop + delete the service
#
# After a Windows password change the service cannot log on until you re-run this script.
param([switch]$Uninstall, [pscredential]$Credential)
$ErrorActionPreference = 'Stop'

$Name   = 'AgentBridge'
$Repo   = $PSScriptRoot
$BinDir = Join-Path $Repo 'bin'
$Exe    = Join-Path $BinDir 'agent-bridge.exe'
$Target = 'K:\cache\cargo-target\discord-agent-bridge\release\agent-bridge.exe'

$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) { throw 'Run this from an elevated PowerShell.' }

function Stop-Bridge {
    $s = Get-Service -Name $Name -ErrorAction SilentlyContinue
    if ($s -and $s.Status -ne 'Stopped') { Stop-Service -Name $Name -Force; $s.WaitForStatus('Stopped', '00:00:40') }
    # a console copy would answer every message twice
    Get-Process -Name 'agent-bridge' -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "stopping agent-bridge $($_.Id)"; Stop-Process -Id $_.Id -Force }
}

if ($Uninstall) {
    Stop-Bridge
    if (Get-Service -Name $Name -ErrorAction SilentlyContinue) { sc.exe delete $Name | Out-Null; Write-Host "service $Name deleted" }
    return
}

# --- account ------------------------------------------------------------------------------------
$user = "$env:USERDOMAIN\$env:USERNAME"
if (-not $Credential) { $Credential = Get-Credential -UserName $user -Message "Password of $user (the Windows account password, not the PIN). The service runs as this account." }
Add-Type -AssemblyName System.DirectoryServices.AccountManagement
$ctx = New-Object System.DirectoryServices.AccountManagement.PrincipalContext('Machine')
if (-not $ctx.ValidateCredentials($env:USERNAME, $Credential.GetNetworkCredential().Password)) { throw "Wrong password for $user." }

# "Log on as a service" right (sc.exe / New-Service do not grant it)
$sid = (New-Object Security.Principal.NTAccount($user)).Translate([Security.Principal.SecurityIdentifier]).Value
$inf = Join-Path 'K:\scratch' 'agentbridge-rights.inf'
$sdb = Join-Path 'K:\scratch' 'agentbridge-rights.sdb'
secedit /export /cfg $inf /areas USER_RIGHTS | Out-Null
$lines = [Collections.Generic.List[string]](Get-Content -LiteralPath $inf)
$i = $lines.FindIndex([Predicate[string]] { param($l) $l -match '^SeServiceLogonRight\s*=' })
if ($i -ge 0 -and $lines[$i] -match "\*$sid(,|$)") {
    Write-Host 'log on as a service: already granted'
} else {
    if ($i -ge 0) { $lines[$i] = $lines[$i] + ",*$sid" }
    else { $lines.Insert($lines.IndexOf('[Privilege Rights]') + 1, "SeServiceLogonRight = *$sid") }
    Set-Content -LiteralPath $inf -Value $lines -Encoding Unicode
    secedit /configure /db $sdb /cfg $inf /areas USER_RIGHTS | Out-Null
    Write-Host "log on as a service: granted to $user"
}
Remove-Item -LiteralPath $inf, $sdb -ErrorAction SilentlyContinue

# --- build --------------------------------------------------------------------------------------
Push-Location -LiteralPath $Repo
try { cargo build --release; if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' } } finally { Pop-Location }
Stop-Bridge
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
Copy-Item -LiteralPath $Target -Destination $Exe -Force

# --- service ------------------------------------------------------------------------------------
$bin = "`"$Exe`" service"
if (Get-Service -Name $Name -ErrorAction SilentlyContinue) {
    # Win32_Service.Change keeps the password off any command line
    $r = Invoke-CimMethod -InputObject (Get-CimInstance Win32_Service -Filter "Name='$Name'") -MethodName Change `
        -Arguments @{ PathName = $bin; StartName = $user; StartPassword = $Credential.GetNetworkCredential().Password }
    if ($r.ReturnValue -ne 0) { throw "Win32_Service.Change failed ($($r.ReturnValue))" }
} else {
    New-Service -Name $Name -DisplayName 'Discord Agent Bridge' -BinaryPathName $bin -Credential $Credential -StartupType Automatic | Out-Null
}
sc.exe config $Name start= delayed-auto | Out-Null
sc.exe description $Name 'Relays the Claude Code and Antigravity CLIs to Discord (#claude, #antigravity), owner only. E:\Discord Agent Bridge' | Out-Null
sc.exe failure $Name reset= 86400 actions= restart/5000/restart/30000/restart/60000 | Out-Null
Start-Service -Name $Name
Write-Host "service $Name running as $user"
Start-Sleep -Seconds 8
$log = Get-ChildItem -LiteralPath (Join-Path $Repo 'state\logs') -Filter 'bridge*.log' | Sort-Object LastWriteTime | Select-Object -Last 1
if ($log) { Get-Content -LiteralPath $log.FullName -Tail 8 }
