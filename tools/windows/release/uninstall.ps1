<#
  Pyn 输入法 Windows 卸载脚本（安装时会复制到安装目录）。

  用法：在“设置 > 应用 > 已安装的应用”里卸载“Pyn 输入法”；或开始菜单里的“卸载 Pyn”；
  或者
    powershell -ExecutionPolicy Bypass -File uninstall.ps1 [-Dir <目录>] [-RemoveUserData | -KeepUserData]
                                                          [-Quiet] [-NoPause] [-DryRun]

    -RemoveUserData  同时删除个人数据（%LOCALAPPDATA%\Pyn：学到的词、配置、日志），不再询问。
    -KeepUserData    保留个人数据，不再询问。
    -Quiet           无人值守：不提问（保留个人数据）、不等按键。
    -NoPause         结束后不等按键。
    -DryRun          只列出将要执行的步骤，不改动系统，也不需要管理员权限。

  需要管理员权限，脚本会自动请求。日志：%TEMP%\pyn-uninstall-<时间>.log
  退出码：0 成功；2 有步骤没完成（详见日志）；4 已取消；1223 没有获得管理员权限；
          1 是 PowerShell 没能运行脚本（比如被组策略禁止）。
#>
[CmdletBinding()]
param(
    [string]$Dir = '',
    [switch]$RemoveUserData,
    [switch]$KeepUserData,
    [switch]$Quiet,
    [switch]$NoPause,
    [switch]$DryRun,
    [switch]$Elevated,
    [string]$DataDir = ''
)
$ErrorActionPreference = 'Stop'

$Clsid = '{A94E2C1B-7D3F-4E8A-9B12-6C5F8A3D0101}'
$TipId = "0804:$Clsid{A94E2C1B-7D3F-4E8A-9B12-6C5F8A3D0102}"
$UninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Pyn'
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$RunValue = 'PynServer'
# 服务除了按用户区分的 pipe，还在这个所有用户共用的旧名上监听（给升级前已经加载的输入法 DLL 用）。
$CompatPipe = '\\.\pipe\PynTSF_v1'
$Stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$LogPath = Join-Path $env:TEMP "pyn-uninstall-$Stamp.log"
$PowerShellExe = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$Reg64 = Join-Path $env:SystemRoot 'System32\regsvr32.exe'
$Reg32 = Join-Path $env:SystemRoot 'SysWOW64\regsvr32.exe'
$StartMenuDir = [IO.Path]::Combine([Environment]::GetFolderPath('CommonPrograms'), 'Pyn')
$LegacyShortcut = [IO.Path]::Combine([Environment]::GetFolderPath('Programs'), 'Pyn 设置.lnk')
# 只删除这些名字的文件，避免 -Dir 指错时误删别的东西。
$OwnedFilePattern = '^(ime_tsf.*\.dll|ime-server\.exe|ime-settings\.exe|uninstall\.(ps1|cmd)|install\.(ps1|cmd)|generation\.txt|README\.txt|ime_model\.bin|reranker\.bin)(\.old.*)?$'

$script:StepNo = 0
$script:Failures = New-Object System.Collections.Generic.List[string]
$script:RebootPending = 0

# ---------------------------------------------------------------- 通用工具

function Test-Admin {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    return (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Format-Arg([string]$Value) { return '"' + $Value.TrimEnd('\') + '"' }

function Test-Interactive {
    if ($Quiet) { return $false }
    try { if ([Console]::IsInputRedirected) { return $false } } catch { }
    return [Environment]::UserInteractive
}

function Wait-AnyKey([string]$Prompt = '按任意键关闭窗口…') {
    if (-not (Test-Interactive)) { return }
    Write-Host ''
    Write-Host $Prompt -NoNewline
    try { $null = $Host.UI.RawUI.ReadKey('NoEcho,IncludeKeyDown') }
    catch { try { $null = Read-Host } catch { } }
    Write-Host ''
}

# 返回 'keep' / 'remove' / 'cancel'。
function Read-UninstallChoice([string]$InstallDir, [string]$UserData) {
    Write-Host ''
    Write-Host "即将卸载 Pyn 输入法（$InstallDir）。" -ForegroundColor Cyan
    Write-Host "个人数据（学到的词、配置、日志）保存在 $UserData。"
    Write-Host '  回车      卸载，保留个人数据（以后重装还能接着用）'
    Write-Host '  D         卸载，同时删除个人数据'
    Write-Host '  N 或 Esc  取消'
    while ($true) {
        Write-Host '请选择：' -NoNewline
        $key = $null
        try { $key = $Host.UI.RawUI.ReadKey('NoEcho,IncludeKeyDown') } catch { }
        if ($null -eq $key) {
            $line = Read-Host
            $c = if ($line) { $line.Trim().ToUpperInvariant() } else { '' }
        } elseif ($key.VirtualKeyCode -eq 13) { $c = '' }
        elseif ($key.VirtualKeyCode -eq 27) { $c = 'N' }
        else { $c = ([string]$key.Character).ToUpperInvariant() }
        Write-Host ''
        switch ($c) {
            '' { return 'keep' }
            'D' { return 'remove' }
            'N' { return 'cancel' }
        }
    }
}

function Initialize-Native {
    if ('PynSetup.Native' -as [type]) { return }
    Add-Type -Namespace PynSetup -Name Native -MemberDefinition @'
[DllImport("input.dll", CharSet = CharSet.Unicode)]
public static extern bool InstallLayoutOrTip(string psz, uint dwFlags);
[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
public static extern bool MoveFileEx(string lpExistingFileName, string lpNewFileName, int dwFlags);
'@
}

function Get-RegisteredDllPath([string]$View) {
    try {
        $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey(
            [Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]$View)
        try {
            $key = $base.OpenSubKey("SOFTWARE\Classes\CLSID\$Clsid\InprocServer32")
            if ($null -ne $key) { try { return [string]$key.GetValue('') } finally { $key.Close() } }
        } finally { $base.Close() }
    } catch { }
    return $null
}

function Remove-RegistryTree([string]$View, [string]$SubKey) {
    $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey(
        [Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]$View)
    try { $base.DeleteSubKeyTree($SubKey, $false) } finally { $base.Close() }
}

function Test-PendingDelete([string]$Path) {
    try {
        $ops = (Get-ItemProperty -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager' `
                -Name PendingFileRenameOperations -ErrorAction Stop).PendingFileRenameOperations
        return (@($ops) -contains ('\??\' + $Path))
    } catch { return $false }
}

function Remove-OrSchedule([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return $true }
    try {
        if (Test-Path -LiteralPath $Path -PathType Container) { [IO.Directory]::Delete($Path, $false) }
        else { Remove-Item -LiteralPath $Path -Force -ErrorAction Stop }
        return $true
    } catch { }
    $full = [IO.Path]::GetFullPath($Path)
    if (-not (Test-PendingDelete $full)) {
        Initialize-Native
        if ([PynSetup.Native]::MoveFileEx($full, $null, 4)) { $script:RebootPending++ }  # MOVEFILE_DELAY_UNTIL_REBOOT
    }
    return $false
}

function Get-ProcessesIn([string]$Name, [string]$InstallDir) {
    $exe = [IO.Path]::Combine($InstallDir, "$Name.exe")
    return @(Get-Process -Name $Name -ErrorAction SilentlyContinue | Where-Object {
            $path = $null
            try { $path = $_.Path } catch { }
            $path -and ($path -ieq $exe)
        })
}

function Stop-PynProcesses([string]$InstallDir) {
    $srv = [IO.Path]::Combine($InstallDir, 'ime-server.exe')
    if (Test-Path -LiteralPath $srv) {
        # 先发到当前用户的 pipe（默认）；用别的管理员账号提权时那个名字对不上，再发到共用的旧 pipe 名。
        foreach ($shutdownArgs in @('--shutdown', ('--pipe {0} --shutdown' -f $CompatPipe))) {
            if (@(Get-ProcessesIn 'ime-server' $InstallDir).Count -eq 0) { break }
            try {
                $sp = Start-Process -FilePath $srv -ArgumentList $shutdownArgs -WindowStyle Hidden -PassThru
                $null = $sp.WaitForExit(3000)
            } catch { }
        }
    }
    foreach ($p in @(Get-ProcessesIn 'ime-settings' $InstallDir)) {
        try { $null = $p.CloseMainWindow() } catch { }
    }
    for ($i = 0; $i -lt 25; $i++) {
        if (@(Get-ProcessesIn 'ime-server' $InstallDir).Count + @(Get-ProcessesIn 'ime-settings' $InstallDir).Count -eq 0) { break }
        Start-Sleep -Milliseconds 200
    }
    foreach ($p in @(Get-ProcessesIn 'ime-server' $InstallDir) + @(Get-ProcessesIn 'ime-settings' $InstallDir)) {
        try { Stop-Process -Id $p.Id -Force -ErrorAction Stop } catch { }
    }
}

function Invoke-Regsvr([string]$Exe, [string[]]$Arguments, [int]$TimeoutMs = 60000) {
    $p = Start-Process -FilePath $Exe -ArgumentList $Arguments -PassThru
    $null = $p.Handle
    if (-not $p.WaitForExit($TimeoutMs)) {
        try { $p.Kill() } catch { }
        return -1
    }
    return $p.ExitCode
}

# 每一步单独处理错误：一步失败不影响后面的清理，最后统一报告。
function Invoke-Step([string]$Title, [scriptblock]$Action, [string[]]$Detail = @()) {
    $script:StepNo++
    $prefix = if ($DryRun) { '[DryRun] ' } else { '' }
    Write-Host ('{0}{1,2}. {2}' -f $prefix, $script:StepNo, $Title)
    foreach ($line in $Detail) { if ($line) { Write-Host "      $line" -ForegroundColor DarkGray } }
    if ($DryRun) { return }
    try { & $Action }
    catch {
        $script:Failures.Add("$Title：$($_.Exception.Message)")
        Write-Host "      没完成：$($_.Exception.Message)" -ForegroundColor Red
    }
}

# ---------------------------------------------------------------- 确定要卸载的位置（只读）

$target = $Dir
if (-not $target) {
    try { $target = (Get-ItemProperty -LiteralPath $UninstallKey -Name InstallLocation -ErrorAction Stop).InstallLocation } catch { }
}
if (-not $target) {
    $registered = Get-RegisteredDllPath 'Registry64'
    if ($registered -and ($registered -notmatch '\\target\\')) { $target = Split-Path -Parent $registered }
}
if (-not $target) { $target = Join-Path $env:ProgramFiles 'Pyn' }
$InstallDir = [IO.Path]::GetFullPath($target).TrimEnd('\')
if (-not $DataDir) { $DataDir = Join-Path $env:LOCALAPPDATA 'Pyn' }

# ---------------------------------------------------------------- 入口：位数、确认、管理员权限

if ([Environment]::Is64BitOperatingSystem -and -not [Environment]::Is64BitProcess) {
    $ps64 = Join-Path $env:SystemRoot 'SysNative\WindowsPowerShell\v1.0\powershell.exe'
    if (Test-Path -LiteralPath $ps64) {
        $fwd = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', (Format-Arg $PSCommandPath), '-Dir', (Format-Arg $InstallDir))
        foreach ($n in 'RemoveUserData', 'KeepUserData', 'Quiet', 'NoPause', 'DryRun', 'Elevated') {
            if ((Get-Variable -Name $n -ValueOnly).IsPresent) { $fwd += "-$n" }
        }
        $p = Start-Process -FilePath $ps64 -ArgumentList $fwd -NoNewWindow -PassThru
        $null = $p.Handle
        $p.WaitForExit()
        exit $p.ExitCode
    }
}

# 个人数据：命令行指定 > 交互询问（默认保留）> 安静模式保留。
$choice = if ($RemoveUserData) { 'remove' } elseif ($KeepUserData -or $Quiet -or $DryRun -or -not (Test-Interactive)) { 'keep' } else { $null }
if ($null -eq $choice) {
    $choice = Read-UninstallChoice $InstallDir $DataDir
    if ($choice -eq 'cancel') {
        Write-Host '已取消，没有做任何改动。'
        exit 4
    }
}

if (-not $DryRun -and -not (Test-Admin)) {
    if ($Elevated) {
        Write-Host '没能获得管理员权限，无法卸载。' -ForegroundColor Red
        Wait-AnyKey '按任意键退出…'
        exit 1223
    }
    Write-Host '卸载 Pyn 需要管理员权限，正在请求…（请在弹出的提示里点“是”）'
    $fwd = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', (Format-Arg $PSCommandPath),
        '-Dir', (Format-Arg $InstallDir), '-DataDir', (Format-Arg $DataDir), '-Elevated',
        $(if ($choice -eq 'remove') { '-RemoveUserData' } else { '-KeepUserData' }))
    if ($Quiet) { $fwd += '-Quiet' }
    if ($NoPause) { $fwd += '-NoPause' }
    try {
        $p = Start-Process -FilePath $PowerShellExe -Verb RunAs -PassThru -ArgumentList $fwd
    } catch {
        Write-Host '已取消：没有管理员权限，无法卸载。' -ForegroundColor Yellow
        if (-not $NoPause) { Wait-AnyKey '按任意键退出…' }
        exit 1223
    }
    if (($NoPause -or $Quiet) -and $p) {
        $null = $p.Handle
        $p.WaitForExit()
        exit $p.ExitCode
    }
    exit 0
}

# 不占用安装目录，免得目录删不掉。
try { Set-Location -LiteralPath $env:SystemRoot } catch { }
$transcribing = $false
if (-not $DryRun) {
    try { Start-Transcript -LiteralPath $LogPath -Force | Out-Null; $transcribing = $true } catch { }
}

trap {
    Write-Host ''
    Write-Host "卸载程序出错：$($_.Exception.Message)" -ForegroundColor Red
    Write-Host ($_.InvocationInfo.PositionMessage) -ForegroundColor DarkGray
    if ($transcribing) { Write-Host "日志：$LogPath"; try { Stop-Transcript | Out-Null } catch { } }
    Wait-AnyKey '按任意键退出…'
    exit 2
}

# ---------------------------------------------------------------- 卸载

$Dll64 = [IO.Path]::Combine($InstallDir, 'ime_tsf.dll')
$Dll86 = [IO.Path]::Combine($InstallDir, 'ime_tsf_x86.dll')
$version = $null
try { $version = (Get-ItemProperty -LiteralPath $UninstallKey -Name DisplayVersion -ErrorAction Stop).DisplayVersion } catch { }

Write-Host ''
Write-Host ('卸载 Pyn 输入法 {0}' -f $version).TrimEnd() -ForegroundColor Cyan
if ($DryRun) { Write-Host 'DryRun：只列出将要执行的步骤，不会改动系统。' -ForegroundColor Yellow }
Write-Host "安装目录：$InstallDir"
Write-Host ("个人数据：{0}（{1}）" -f $DataDir, $(if ($choice -eq 'remove') { '删除' } else { '保留' }))
if (-not $DryRun) { Write-Host "日志：$LogPath" }
Write-Host ''

$looksInstalled = (Test-Path -LiteralPath $Dll64) -or (Test-Path -LiteralPath ([IO.Path]::Combine($InstallDir, 'ime-server.exe')))
if (-not $looksInstalled) {
    Write-Host "注意：$InstallDir 里没有找到 Pyn 的程序文件，只清理注册信息和快捷方式。" -ForegroundColor Yellow
}
if (-not $DryRun) { Initialize-Native }

Invoke-Step '结束正在运行的 Pyn 后台服务和设置程序' {
    Stop-PynProcesses $InstallDir
}

Invoke-Step '恢复安装 Pyn 之前的默认输入法' {
    if (Test-Path -LiteralPath $Dll64) {
        $null = Invoke-Regsvr $Reg64 @('/u', '/n', '/i:restore-default', '/s', (Format-Arg $Dll64))
    }
}

Invoke-Step '从输入法列表移除 Pyn' {
    $null = [PynSetup.Native]::InstallLayoutOrTip($TipId, 1)  # ILOT_UNINSTALL
}

Invoke-Step '注销输入法组件（regsvr32 /u）' {
    if ((Test-Path -LiteralPath $Reg32) -and (Test-Path -LiteralPath $Dll86)) {
        $null = Invoke-Regsvr $Reg32 @('/u', '/s', (Format-Arg $Dll86))
    }
    if (Test-Path -LiteralPath $Dll64) {
        $null = Invoke-Regsvr $Reg64 @('/u', '/s', (Format-Arg $Dll64))
    }
    # 组件文件缺失或注销不干净时，直接删掉残留的注册信息。
    foreach ($view in 'Registry64', 'Registry32') {
        $registered = Get-RegisteredDllPath $view
        if ($registered -and ($registered -notlike "$InstallDir\*") -and (Test-Path -LiteralPath $registered)) {
            Write-Host "      保留其他位置的注册：$registered" -ForegroundColor DarkGray
            continue
        }
        Remove-RegistryTree $view "SOFTWARE\Classes\CLSID\$Clsid"
    }
    foreach ($view in 'Registry64', 'Registry32') {
        if (-not (Get-RegisteredDllPath $view)) { Remove-RegistryTree $view "SOFTWARE\Microsoft\CTF\TIP\$Clsid" }
    }
}

Invoke-Step '删除当前用户的输入法设置和开机启动项' {
    Remove-Item -LiteralPath "HKCU:\Software\Microsoft\CTF\TIP\$Clsid" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-ItemProperty -LiteralPath $RunKey -Name $RunValue -ErrorAction SilentlyContinue
}

Invoke-Step '删除开始菜单快捷方式' -Detail @($StartMenuDir, $LegacyShortcut) {
    if (Test-Path -LiteralPath $StartMenuDir) { Remove-Item -LiteralPath $StartMenuDir -Recurse -Force }
    Remove-Item -LiteralPath $LegacyShortcut -Force -ErrorAction SilentlyContinue
}

Invoke-Step '删除“应用和功能”里的卸载信息' {
    if (Test-Path -LiteralPath $UninstallKey) { Remove-Item -LiteralPath $UninstallKey -Recurse -Force }
}

Invoke-Step "删除程序文件（$InstallDir）" -Detail @('只删 Pyn 自己的文件；被占用的文件在重启后删除') {
    if (-not (Test-Path -LiteralPath $InstallDir -PathType Container)) { return }
    $files = @(Get-ChildItem -LiteralPath $InstallDir -Recurse -File -Force -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -match $OwnedFilePattern })
    foreach ($f in $files) { $null = Remove-OrSchedule $f.FullName }
    $left = @(Get-ChildItem -LiteralPath $InstallDir -Recurse -File -Force -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -notmatch $OwnedFilePattern })
    if ($left.Count -gt 0) {
        Write-Host "      安装目录里还有 $($left.Count) 个不是 Pyn 的文件，已保留：$InstallDir" -ForegroundColor Yellow
    } else {
        # 重启时按登记顺序删除：先文件，再 models，最后安装目录。
        $models = [IO.Path]::Combine($InstallDir, 'models')
        if (Test-Path -LiteralPath $models) { $null = Remove-OrSchedule $models }
        $null = Remove-OrSchedule $InstallDir
    }
}

Invoke-Step '删除自动更新下载的安装包' -Detail @([IO.Path]::Combine($DataDir, 'updates')) {
    $updates = [IO.Path]::Combine($DataDir, 'updates')
    if (Test-Path -LiteralPath $updates) { Remove-Item -LiteralPath $updates -Recurse -Force }
}

if ($choice -eq 'remove') {
    Invoke-Step '删除个人数据（学到的词、配置、日志）' -Detail @($DataDir) {
        if (Test-Path -LiteralPath $DataDir) { Remove-Item -LiteralPath $DataDir -Recurse -Force }
    }
}

Write-Host ''
if ($DryRun) {
    Write-Host 'DryRun 结束：上面是实际卸载会执行的步骤，没有改动任何东西。' -ForegroundColor Green
    exit 0
}
if ($script:Failures.Count -eq 0) {
    Write-Host 'Pyn 已卸载。' -ForegroundColor Green
} else {
    Write-Host "Pyn 已卸载，但有 $($script:Failures.Count) 步没完成：" -ForegroundColor Yellow
    foreach ($f in $script:Failures) { Write-Host "  - $f" -ForegroundColor Yellow }
}
Write-Host '默认输入法会恢复成安装 Pyn 之前的设置；如果不对，可以在 设置 > 时间和语言 > 语言和区域 里修改。'
Write-Host '已经打开的程序重新打开后就不会再加载 Pyn。'
if ($script:RebootPending -gt 0) {
    Write-Host "有 $($script:RebootPending) 个文件正被已打开的程序使用，下次重启电脑时会自动删除。"
}
if ($choice -eq 'remove') {
    if (Test-Path -LiteralPath $DataDir) { Write-Host "个人数据没能全部删除：$DataDir" -ForegroundColor Yellow }
    else { Write-Host '个人数据已删除。' }
} else {
    Write-Host "个人数据保留在 $DataDir，以后重装会接着用；不需要的话可以直接删掉这个文件夹。"
}
Write-Host "日志：$LogPath" -ForegroundColor DarkGray
if ($transcribing) { try { Stop-Transcript | Out-Null } catch { } }
if (-not $NoPause) { Wait-AnyKey }
exit $(if ($script:Failures.Count -eq 0) { 0 } else { 2 })
