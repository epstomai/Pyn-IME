<#
  Pyn 输入法 Windows 安装脚本（随 release 包分发）。

  用法：双击 install.cmd；或者
    powershell -ExecutionPolicy Bypass -File install.ps1 [-Dir <目录>] [-DryRun] [-NoPause] [-Quiet]

    -Dir      安装目录。默认沿用已安装的位置，否则是 %ProgramFiles%\Pyn。
    -DryRun   只列出将要执行的步骤，不改动系统，也不需要管理员权限。
    -NoPause  成功后不等按键（自动更新用）；失败时仍会停下来显示原因。
    -Quiet    无人值守：不提问、不等按键，看退出码和日志。

  需要管理员权限（注册 COM/TSF 要写 HKLM），脚本会自动请求。
  日志：%TEMP%\pyn-install-<时间>.log
  退出码：0 成功；2 失败，改动已撤销；3 失败，部分改动没能撤销；4 安装前检查没通过或已取消（没有改动）；
          1223 没有获得管理员权限；1 是 PowerShell 没能运行脚本（比如被组策略禁止）。
#>
[CmdletBinding()]
param(
    [string]$Dir = '',
    [switch]$DryRun,
    [switch]$NoPause,
    [switch]$Quiet,
    [switch]$Elevated
)
$ErrorActionPreference = 'Stop'

$Clsid = '{A94E2C1B-7D3F-4E8A-9B12-6C5F8A3D0101}'
$ProfileGuid = '{A94E2C1B-7D3F-4E8A-9B12-6C5F8A3D0102}'
$LangId = '0x00000804'
$TipId = "0804:$Clsid$ProfileGuid"
$ZhCnAssemblyKey = 'HKCU:\Software\Microsoft\CTF\Assemblies\0x00000804\{34745C63-B2F0-4784-8B67-5E12C8701A31}'
$UninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Pyn'
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$RunValue = 'PynServer'
# 服务除了按用户区分的 pipe，还在这个所有用户共用的旧名上监听（给升级前已经加载的输入法 DLL 用）。
$CompatPipe = '\\.\pipe\PynTSF_v1'
$ProjectUrl = 'https://github.com/epstomai/Pyn-IME'
$Payload = @('ime_tsf.dll', 'ime_tsf_x86.dll', 'ime-server.exe', 'ime-settings.exe',
    'models\ime_model.bin', 'models\reranker.bin', 'uninstall.ps1', 'uninstall.cmd')
$Stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$LogPath = Join-Path $env:TEMP "pyn-install-$Stamp.log"
$PowerShellExe = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$Reg64 = Join-Path $env:SystemRoot 'System32\regsvr32.exe'
$Reg32 = Join-Path $env:SystemRoot 'SysWOW64\regsvr32.exe'
$StartMenuDir = [IO.Path]::Combine([Environment]::GetFolderPath('CommonPrograms'), 'Pyn')
$LegacyShortcut = [IO.Path]::Combine([Environment]::GetFolderPath('Programs'), 'Pyn 设置.lnk')
$Src = $PSScriptRoot

$script:StepNo = 0
$script:Undo = New-Object System.Collections.ArrayList
$script:AfterUndo = New-Object System.Collections.ArrayList
$script:Backups = New-Object System.Collections.ArrayList
$script:RollbackErrors = 0
$script:RebootPending = 0
$transcribing = $false

# ---------------------------------------------------------------- 通用工具

function Test-Admin {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    return (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Exit-Installer([int]$Code) {
    if ($transcribing) { try { Stop-Transcript | Out-Null } catch { } }
    exit $Code
}

# Windows PowerShell 5.1 的 Start-Process 不会给参数加引号；去掉结尾的 \，免得它转义掉引号。
function Format-Arg([string]$Value) { return '"' + $Value.TrimEnd('\') + '"' }

function Get-ForwardArgs {
    $list = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', (Format-Arg $PSCommandPath))
    if ($Dir) { $list += @('-Dir', (Format-Arg $Dir)) }
    if ($DryRun) { $list += '-DryRun' }
    if ($NoPause) { $list += '-NoPause' }
    if ($Quiet) { $list += '-Quiet' }
    return $list
}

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

function Read-YesNo([string]$Question, [bool]$Default) {
    if ($DryRun -or $NoPause -or -not (Test-Interactive)) { return $Default }
    $hint = if ($Default) { '[Y/n]' } else { '[y/N]' }
    $answer = Read-Host "$Question $hint"
    if ([string]::IsNullOrWhiteSpace($answer)) { return $Default }
    return ($answer.Trim() -match '^(y|yes|是)$')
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

function Get-OsArchitecture {
    try {
        $a = (Get-CimInstance -ClassName Win32_Processor -ErrorAction Stop | Select-Object -First 1).Architecture
        switch ([int]$a) { 12 { return 'ARM64' } 9 { return 'x64' } 0 { return 'x86' } 5 { return 'ARM' } }
    } catch { }
    $p = $env:PROCESSOR_ARCHITEW6432
    if (-not $p) { $p = $env:PROCESSOR_ARCHITECTURE }
    switch ($p) { 'ARM64' { return 'ARM64' } 'AMD64' { return 'x64' } 'x86' { return 'x86' } }
    return [string]$p
}

function Get-FileProductVersion([string]$Path) {
    try {
        $v = (Get-Item -LiteralPath $Path -ErrorAction Stop).VersionInfo.ProductVersion
        if ($v) { return $v.Trim() }
    } catch { }
    return $null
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

function Get-UninstallValue([string]$Name) {
    try { return (Get-ItemProperty -LiteralPath $UninstallKey -Name $Name -ErrorAction Stop).$Name }
    catch { return $null }
}

function Test-PynIsZhCnDefault {
    try {
        $p = Get-ItemProperty -LiteralPath $ZhCnAssemblyKey -ErrorAction Stop
        return ([string]$p.Default -eq $Clsid) -and ([string]$p.Profile -eq $ProfileGuid)
    } catch { return $false }
}

function Get-RegistrySnapshot([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return $null }
    $key = Get-Item -LiteralPath $Path
    $values = @()
    foreach ($name in $key.GetValueNames()) {
        $values += [pscustomobject]@{
            Name  = $name
            Value = $key.GetValue($name, $null, 'DoNotExpandEnvironmentNames')
            Kind  = [string]$key.GetValueKind($name)
        }
    }
    return , $values
}

function Restore-RegistrySnapshot([string]$Path, $Snapshot) {
    if (Test-Path -LiteralPath $Path) { Remove-Item -LiteralPath $Path -Recurse -Force }
    if ($null -eq $Snapshot) { return }
    New-Item -Path $Path -Force | Out-Null
    foreach ($v in $Snapshot) {
        New-ItemProperty -LiteralPath $Path -Name $v.Name -Value $v.Value -PropertyType $v.Kind -Force | Out-Null
    }
}

# ---------------------------------------------------------------- 文件

function Test-PendingDelete([string]$Path) {
    try {
        $ops = (Get-ItemProperty -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager' `
                -Name PendingFileRenameOperations -ErrorAction Stop).PendingFileRenameOperations
        return (@($ops) -contains ('\??\' + $Path))
    } catch { return $false }
}

# 删不掉（正被已打开的程序占用）就登记为重启后删除；同一路径只登记一次。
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

function Remove-DirOrSchedule([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    try { Remove-Item -LiteralPath $Path -Recurse -Force -ErrorAction Stop; return } catch { }
    $items = @(Get-ChildItem -LiteralPath $Path -Recurse -Force -ErrorAction SilentlyContinue |
            Sort-Object { $_.FullName.Length } -Descending)
    foreach ($i in $items) { $null = Remove-OrSchedule $i.FullName }
    $null = Remove-OrSchedule $Path
}

# 升级时被改名留下的旧文件：*.old、*.old.<时间> 等。
function Get-StaleFiles([string]$InstallDir) {
    foreach ($d in @($InstallDir, ([IO.Path]::Combine($InstallDir, 'models')))) {
        if (Test-Path -LiteralPath $d -PathType Container) {
            Get-ChildItem -LiteralPath $d -File -Force -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -match '\.old(\.|$)' }
        }
    }
}

# 新文件放不回去时先改名再登记删除，旧文件改回原名。
function Restore-Backup([string]$Target, [string]$Backup) {
    if (Test-Path -LiteralPath $Target) {
        try { Remove-Item -LiteralPath $Target -Force -ErrorAction Stop }
        catch {
            $aside = "$Target.old.$Stamp-rollback"
            Rename-Item -LiteralPath $Target -NewName (Split-Path $aside -Leaf) -Force
            $null = Remove-OrSchedule $aside
        }
    }
    Rename-Item -LiteralPath $Backup -NewName (Split-Path $Target -Leaf) -Force
}

# ---------------------------------------------------------------- 进程与注册

function Get-ServerProcesses([string]$InstallDir) {
    $exe = [IO.Path]::Combine($InstallDir, 'ime-server.exe')
    return @(Get-Process -Name 'ime-server' -ErrorAction SilentlyContinue | Where-Object {
            $path = $null
            try { $path = $_.Path } catch { }
            $path -and ($path -ieq $exe)
        })
}

# 先让服务自己退出（保存好学到的词），等不到再强制结束。
function Stop-Server([string]$InstallDir) {
    $before = @(Get-ServerProcesses $InstallDir).Count
    if ($before -eq 0) { return 0 }
    $exe = [IO.Path]::Combine($InstallDir, 'ime-server.exe')
    if (Test-Path -LiteralPath $exe) {
        # 先发到当前用户的 pipe（默认）；用别的管理员账号提权时那个名字对不上，再发到共用的旧 pipe 名。
        foreach ($shutdownArgs in @('--shutdown', ('--pipe {0} --shutdown' -f $CompatPipe))) {
            if (@(Get-ServerProcesses $InstallDir).Count -eq 0) { break }
            try {
                $sp = Start-Process -FilePath $exe -ArgumentList $shutdownArgs -WindowStyle Hidden -PassThru
                $null = $sp.WaitForExit(3000)
            } catch { }
        }
    }
    for ($i = 0; $i -lt 25 -and @(Get-ServerProcesses $InstallDir).Count -gt 0; $i++) { Start-Sleep -Milliseconds 200 }
    foreach ($p in @(Get-ServerProcesses $InstallDir)) {
        try { Stop-Process -Id $p.Id -Force -ErrorAction Stop } catch { }
    }
    Start-Sleep -Milliseconds 300
    if (@(Get-ServerProcesses $InstallDir).Count -gt 0) {
        Write-Warning '有后台服务进程没能结束；正在使用的文件会改名后替换。'
    }
    return $before
}

# 只等 regsvr32 本身：Start-Process -Wait 还会等它拉起的子进程。
function Invoke-Regsvr([string]$Exe, [string[]]$Arguments, [int]$TimeoutMs = 60000) {
    $p = Start-Process -FilePath $Exe -ArgumentList $Arguments -PassThru
    $null = $p.Handle  # 先拿到句柄，退出后才能读 ExitCode
    if (-not $p.WaitForExit($TimeoutMs)) {
        try { $p.Kill() } catch { }
        return -1
    }
    return $p.ExitCode
}

function Get-RegsvrError([int]$Code, [string]$What) {
    $reason = switch ($Code) {
        (-1) { '超时没有响应' }
        3 { '无法加载组件，可能被安全软件拦截（参见 README 里“安全软件拦截”一节）' }
        4 { '组件缺少注册入口' }
        5 { '组件注册时出错' }
        default { "regsvr32 退出码 $Code" }
    }
    $msg = "注册$What失败：$reason。"
    if ($script:Arch -eq 'ARM64') { $msg += '（ARM64 电脑上可能无法注册 x64 组件。）' }
    return $msg
}

function Unregister-Dlls([string]$Path64, [string]$Path86) {
    # 先让输入法恢复安装前的默认输入法，再注销组件。
    if ($Path64 -and (Test-Path -LiteralPath $Path64)) {
        $null = Invoke-Regsvr $Reg64 @('/u', '/n', '/i:restore-default', '/s', (Format-Arg $Path64))
    }
    if ($Path86 -and (Test-Path -LiteralPath $Reg32) -and (Test-Path -LiteralPath $Path86)) {
        $null = Invoke-Regsvr $Reg32 @('/u', '/s', (Format-Arg $Path86))
    }
    if ($Path64 -and (Test-Path -LiteralPath $Path64)) {
        $null = Invoke-Regsvr $Reg64 @('/u', '/s', (Format-Arg $Path64))
    }
}

function New-Shortcut([string]$Path, [string]$Target, [string]$Arguments, [string]$WorkDir,
    [string]$Icon, [string]$Description) {
    $shell = New-Object -ComObject WScript.Shell
    $lnk = $shell.CreateShortcut($Path)
    $lnk.TargetPath = $Target
    $lnk.Arguments = $Arguments
    $lnk.WorkingDirectory = $WorkDir
    $lnk.IconLocation = $Icon
    $lnk.Description = $Description
    $lnk.Save()
}

# ---------------------------------------------------------------- 步骤与回滚

function Invoke-Step([string]$Title, [scriptblock]$Action, [string[]]$Detail = @()) {
    $script:StepNo++
    $prefix = if ($DryRun) { '[DryRun] ' } else { '' }
    Write-Host ('{0}{1,2}. {2}' -f $prefix, $script:StepNo, $Title)
    foreach ($line in $Detail) { if ($line) { Write-Host "      $line" -ForegroundColor DarkGray } }
    if (-not $DryRun) { & $Action }
}

# 撤销动作带参数保存：脚本块按调用时的作用域取变量，不能依赖创建时的局部变量。
function Add-Undo([string]$What, [scriptblock]$Action, [object[]]$Arguments = @()) {
    $null = $script:Undo.Add([pscustomobject]@{ What = $What; Action = $Action; Arguments = $Arguments })
}

function Invoke-Rollback {
    if ($script:Undo.Count -eq 0 -and $script:AfterUndo.Count -eq 0) { return }
    Write-Host ''
    Write-Host '正在撤销本次安装做的改动…' -ForegroundColor Yellow
    $all = @($script:Undo.ToArray()); [array]::Reverse($all)
    foreach ($u in ($all + @($script:AfterUndo.ToArray()))) {
        try {
            $a = @($u.Arguments)
            & $u.Action @a
            Write-Host "  已撤销：$($u.What)"
        } catch {
            $script:RollbackErrors++
            Write-Host "  没能撤销：$($u.What)（$($_.Exception.Message)）" -ForegroundColor Red
        }
    }
}

# ---------------------------------------------------------------- 入口：位数与管理员权限

# 32 位 PowerShell 看到的是 32 位注册表和 System32 重定向，换 64 位 PowerShell 重跑。
if ([Environment]::Is64BitOperatingSystem -and -not [Environment]::Is64BitProcess) {
    $ps64 = Join-Path $env:SystemRoot 'SysNative\WindowsPowerShell\v1.0\powershell.exe'
    if (Test-Path -LiteralPath $ps64) {
        $p = Start-Process -FilePath $ps64 -ArgumentList (Get-ForwardArgs) -NoNewWindow -PassThru
        $null = $p.Handle
        $p.WaitForExit()
        exit $p.ExitCode
    }
}

if (-not $DryRun -and -not (Test-Admin)) {
    if ($Elevated) {
        Write-Host '没能获得管理员权限，无法安装。' -ForegroundColor Red
        Wait-AnyKey '按任意键退出…'
        exit 1223
    }
    Write-Host '安装 Pyn 需要管理员权限，正在请求…（请在弹出的提示里点“是”）'
    try {
        $p = Start-Process -FilePath $PowerShellExe -Verb RunAs -PassThru `
            -ArgumentList (@(Get-ForwardArgs) + '-Elevated')
    } catch {
        Write-Host '已取消：没有管理员权限，无法安装。' -ForegroundColor Yellow
        if (-not $NoPause) { Wait-AnyKey '按任意键退出…' }
        exit 1223
    }
    # 自动更新/脚本调用时等安装结束，把结果传回去；双击安装时这个窗口直接关闭。
    if (($NoPause -or $Quiet) -and $p) {
        $null = $p.Handle
        $p.WaitForExit()
        exit $p.ExitCode
    }
    exit 0
}

try { Set-Location -LiteralPath $env:SystemRoot } catch { }
if (-not $DryRun) {
    try { Start-Transcript -LiteralPath $LogPath -Force | Out-Null; $transcribing = $true } catch { }
}

# 兜底：任何没被处理的错误都显示出来、撤销已做的改动，窗口不会一闪而过。
trap {
    Write-Host ''
    Write-Host "安装程序出错：$($_.Exception.Message)" -ForegroundColor Red
    Write-Host ($_.InvocationInfo.PositionMessage) -ForegroundColor DarkGray
    Invoke-Rollback
    if ($transcribing) { Write-Host "日志：$LogPath" }
    Wait-AnyKey '按任意键退出…'
    Exit-Installer $(if ($script:RollbackErrors -gt 0) { 3 } else { 2 })
}

# ---------------------------------------------------------------- 安装前检查（只读）

$PackageVersion = Get-FileProductVersion (Join-Path $Src 'ime-server.exe')
if (-not $PackageVersion -and ((Split-Path $Src -Leaf) -match '^Pyn-(.+)-windows$')) { $PackageVersion = $Matches[1] }
$script:Arch = Get-OsArchitecture
$os = [Environment]::OSVersion.Version

$target = $Dir
if (-not $target) { $target = Get-UninstallValue 'InstallLocation' }
if (-not $target) {
    $registered = Get-RegisteredDllPath 'Registry64'
    if ($registered -and ($registered -notmatch '\\target\\')) { $target = Split-Path -Parent $registered }
}
if (-not $target) { $target = Join-Path $env:ProgramFiles 'Pyn' }
$InstallDir = [IO.Path]::GetFullPath($target).TrimEnd('\')

$WasRegistered = Test-Path -LiteralPath "HKLM:\SOFTWARE\Microsoft\CTF\TIP\$Clsid"
$OldDll64 = Get-RegisteredDllPath 'Registry64'
$OldDll86 = Get-RegisteredDllPath 'Registry32'
$OldDir = $null
if ($OldDll64) { $OldDir = Split-Path -Parent $OldDll64 }
$InstalledVersion = Get-UninstallValue 'DisplayVersion'
if (-not $InstalledVersion -and $OldDir) { $InstalledVersion = Get-FileProductVersion (Join-Path $OldDir 'ime-server.exe') }

$Dll64 = [IO.Path]::Combine($InstallDir, 'ime_tsf.dll')
$Dll86 = [IO.Path]::Combine($InstallDir, 'ime_tsf_x86.dll')
$SrvExe = [IO.Path]::Combine($InstallDir, 'ime-server.exe')
$SettingsExe = [IO.Path]::Combine($InstallDir, 'ime-settings.exe')
$UninstallPs1 = [IO.Path]::Combine($InstallDir, 'uninstall.ps1')
$UninstallArgs = '-NoProfile -ExecutionPolicy Bypass -File "{0}"' -f $UninstallPs1

Write-Host ''
Write-Host ('Pyn 输入法安装程序 {0}' -f $PackageVersion).TrimEnd() -ForegroundColor Cyan
if ($DryRun) { Write-Host 'DryRun：只列出将要执行的步骤，不会改动系统。' -ForegroundColor Yellow }
Write-Host ("系统：Windows {0}（{1}）" -f $os, $script:Arch)
Write-Host "安装包：$Src"
Write-Host "安装到：$InstallDir"
if ($WasRegistered) {
    $from = if ($InstalledVersion) { "版本 $InstalledVersion" } else { '旧版本' }
    $where = if ($OldDir) { "，位置 $OldDir" } else { '' }
    $move = if ($OldDir -and ($OldDir -ine $InstallDir)) { '（会改用新的安装目录，旧目录里的文件不会删除）' } else { '' }
    Write-Host "当前状态：已安装（$from$where），这次是升级$move"
} else {
    Write-Host '当前状态：没有安装，这次是全新安装'
}
if (-not $DryRun) { Write-Host "日志：$LogPath" }
Write-Host ''

$problems = New-Object System.Collections.Generic.List[string]
$warnings = New-Object System.Collections.Generic.List[string]
if ($os.Major -lt 10) { $problems.Add("Pyn 需要 Windows 10 或 Windows 11（这台电脑是 Windows $os）。") }
if (-not [Environment]::Is64BitOperatingSystem) { $problems.Add('Pyn 需要 64 位 Windows。') }
if ($script:Arch -eq 'ARM64') {
    if ($os.Build -lt 22000) {
        $problems.Add('这台电脑是 ARM64 处理器，Windows 10 ARM 版不能运行 x64 程序，Pyn 用不了；升级到 Windows 11 后可以安装。')
    } else {
        $warnings.Add('这台电脑是 ARM64 处理器：Pyn 只有 x64/x86 版本，在 x64/x86 程序里能正常使用，在原生 ARM64 程序（比如 ARM64 版浏览器和部分系统应用）里用不了。')
    }
}
$missing = @($Payload | Where-Object { -not (Test-Path -LiteralPath (Join-Path $Src $_) -PathType Leaf) })
if ($missing.Count -gt 0) {
    $problems.Add("安装包不完整，缺少：$($missing -join '、')。请重新下载，完整解压后再运行。")
} else {
    foreach ($m in @('models\ime_model.bin', 'models\reranker.bin')) {
        if ((Get-Item -LiteralPath (Join-Path $Src $m)).Length -lt 1MB) {
            $problems.Add("模型文件 $m 不完整，请重新下载安装包。")
        }
    }
}
if ($InstallDir.Length -le 3) { $problems.Add("不能直接装到磁盘根目录（$InstallDir），请换一个文件夹。") }
elseif (-not (Test-Path -LiteralPath ([IO.Path]::GetPathRoot($InstallDir)))) {
    $problems.Add("找不到安装目录所在的磁盘：$([IO.Path]::GetPathRoot($InstallDir))。")
}
if ($InstallDir -ieq ([IO.Path]::GetFullPath($Src).TrimEnd('\'))) {
    $problems.Add('安装包所在的文件夹就是安装目录：请把安装包解压到别处（比如“下载”文件夹）再运行。')
}
if ($missing.Count -eq 0) {
    $needBytes = 64MB
    foreach ($f in $Payload) { $needBytes += (Get-Item -LiteralPath (Join-Path $Src $f)).Length }
    try {
        $drive = New-Object IO.DriveInfo([IO.Path]::GetPathRoot($InstallDir))
        if ($drive.IsReady -and $drive.AvailableFreeSpace -lt $needBytes) {
            $problems.Add(('{0} 空间不够：大约需要 {1:N0} MB，现在只剩 {2:N0} MB。' -f $drive.Name,
                    ($needBytes / 1MB), ($drive.AvailableFreeSpace / 1MB)))
        }
    } catch { }
}

if ($problems.Count -gt 0) {
    Write-Host '安装前检查没通过，没有做任何改动：' -ForegroundColor Red
    foreach ($m in $problems) { Write-Host "  - $m" -ForegroundColor Red }
    if ($transcribing) { Write-Host "日志：$LogPath" }
    Wait-AnyKey '按任意键退出…'
    Exit-Installer 4
}
foreach ($m in $warnings) { Write-Host "注意：$m" -ForegroundColor Yellow }
if ($warnings.Count -gt 0 -and -not (Read-YesNo '仍然继续安装吗？' $true)) {
    Write-Host '已取消，没有做任何改动。'
    Exit-Installer 4
}

# ---------------------------------------------------------------- 安装

$stale = @(Get-StaleFiles $InstallDir)
$running = @(Get-ServerProcesses $InstallDir)
if ($OldDir -and ($OldDir -ine $InstallDir)) { $running += @(Get-ServerProcesses $OldDir) }
$failure = $null
try {
    if (-not $DryRun) { Initialize-Native }

    Invoke-Step '停止正在运行的 Pyn 后台服务' -Detail @(
        $(if ($running.Count) { "$($running.Count) 个 ime-server.exe 正在运行，先让它保存数据后退出" } else { '没有在运行' })) {
        $null = Stop-Server $InstallDir
        if ($OldDir -and ($OldDir -ine $InstallDir)) { $null = Stop-Server $OldDir }
    }

    if ($stale.Count -gt 0) {
        Invoke-Step '清理之前升级留下的旧文件' -Detail @($stale | ForEach-Object { $_.FullName }) {
            foreach ($f in $stale) { $null = Remove-OrSchedule $f.FullName }
        }
    }

    Invoke-Step "复制程序文件到 $InstallDir" -Detail @(
        ($Payload -join '、'),
        '已有的旧文件先改名为 *.old.<时间>，出错时改回去；安装成功后再删除') {
        foreach ($d in @($InstallDir, ([IO.Path]::Combine($InstallDir, 'models')))) {
            if (-not (Test-Path -LiteralPath $d)) {
                New-Item -ItemType Directory -Path $d -Force | Out-Null
                Add-Undo "删除新建的文件夹 $d" { param($p) Remove-DirOrSchedule $p } @($d)
            }
        }
        foreach ($rel in $Payload) {
            $from = Join-Path $Src $rel
            $to = [IO.Path]::Combine($InstallDir, $rel)
            if (Test-Path -LiteralPath $to) {
                $backup = "$to.old.$Stamp"
                Rename-Item -LiteralPath $to -NewName (Split-Path $backup -Leaf) -Force
                $null = $script:Backups.Add($backup)
                Add-Undo "恢复旧文件 $rel" { param($t, $b) Restore-Backup $t $b } @($to, $backup)
            } else {
                Add-Undo "删除新文件 $rel" { param($t) $null = Remove-OrSchedule $t } @($to)
            }
            Copy-Item -LiteralPath $from -Destination $to -Force
        }
    }

    Invoke-Step '去掉文件的“来自网络”标记（Unblock-File）' {
        foreach ($rel in $Payload) { Unblock-File -LiteralPath ([IO.Path]::Combine($InstallDir, $rel)) }
    }

    Invoke-Step '允许商店应用等沙盒程序读取输入法文件（icacls）' {
        & icacls.exe $InstallDir /grant '*S-1-15-2-1:(OI)(CI)(RX)' /T /Q | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "设置文件权限失败（icacls 退出码 $LASTEXITCODE）。" }
    }

    Invoke-Step '注册输入法组件（32 位和 64 位 regsvr32）' -Detail @(
        $(if ($WasRegistered) { "之前注册的组件：$OldDll64" } else { '之前没有注册过' })) {
        if ($WasRegistered) {
            # 升级出错时，等旧文件放回去以后重新注册旧组件。
            $null = $script:AfterUndo.Add([pscustomobject]@{
                    What      = '重新注册原来的输入法组件'
                    Action    = {
                        param($p64, $p86)
                        if ($p86 -and (Test-Path -LiteralPath $p86) -and (Test-Path -LiteralPath $Reg32)) {
                            $null = Invoke-Regsvr $Reg32 @('/s', (Format-Arg $p86))
                        }
                        if ($p64 -and (Test-Path -LiteralPath $p64)) { $null = Invoke-Regsvr $Reg64 @('/s', (Format-Arg $p64)) }
                    }
                    Arguments = @($OldDll64, $OldDll86)
                })
        } else {
            Add-Undo '注销新注册的输入法组件' { param($p64, $p86) Unregister-Dlls $p64 $p86 } @($Dll64, $Dll86)
        }
        if (Test-Path -LiteralPath $Reg32) {
            $rc = Invoke-Regsvr $Reg32 @('/s', (Format-Arg $Dll86))
            if ($rc -ne 0) { throw (Get-RegsvrError $rc ' 32 位组件') }
        }
        $rc = Invoke-Regsvr $Reg64 @('/s', (Format-Arg $Dll64))
        if ($rc -ne 0) { throw (Get-RegsvrError $rc ' 64 位组件') }
    }

    Invoke-Step '把 Pyn 加到中文输入法列表' {
        if (-not $WasRegistered) {
            Add-Undo '从输入法列表移除 Pyn' {
                [PynSetup.Native]::InstallLayoutOrTip($TipId, 1) | Out-Null  # ILOT_UNINSTALL
                Remove-Item -LiteralPath "HKCU:\Software\Microsoft\CTF\TIP\$Clsid" -Recurse -Force -ErrorAction SilentlyContinue
            }
        }
        if (-not [PynSetup.Native]::InstallLayoutOrTip($TipId, 0)) {
            Write-Warning '没能自动加到输入法列表，可以在“设置 > 时间和语言 > 语言和区域 > 中文 > 键盘”里手动添加 Pyn。'
        }
        $profKey = "HKCU:\Software\Microsoft\CTF\TIP\$Clsid\LanguageProfile\$LangId\$ProfileGuid"
        New-Item -Force -Path $profKey | Out-Null
        Set-ItemProperty -LiteralPath $profKey -Name Enable -Value 1 -Type DWord
    }

    $script:DefaultSet = $false
    if (-not $WasRegistered) {
        Invoke-Step '设为默认中文输入法，并在当前登录中启用' -Detail @(
            '卸载时会恢复安装前的默认输入法',
            '不留下管理员身份的后台服务：万一有就结束它；之后在普通程序里打字时，输入法会以普通权限启动服务') {
            Add-Undo '恢复原来的默认输入法' {
                param($p64)
                if (Test-Path -LiteralPath $p64) { $null = Invoke-Regsvr $Reg64 @('/u', '/n', '/i:restore-default', '/s', (Format-Arg $p64)) }
            } @($Dll64)
            $rc = Invoke-Regsvr $Reg64 @('/n', '/i:activate', '/s', (Format-Arg $Dll64))
            if ($rc -ne 0) { Write-Host "      （当前登录没能立即启用，退出码 $rc；重新打开程序或注销后即可使用）" -ForegroundColor DarkGray }
            $null = Stop-Server $InstallDir
            $script:DefaultSet = Test-PynIsZhCnDefault
        }
    } else {
        Invoke-Step '保留当前的默认输入法设置（升级不改动）' { }
    }

    Invoke-Step '登录时自动启动后台服务（当前用户，普通权限）' -Detail @("$RunKey\$RunValue = `"$SrvExe`"") {
        $old = $null
        try { $old = (Get-ItemProperty -LiteralPath $RunKey -Name $RunValue -ErrorAction Stop).$RunValue } catch { }
        Add-Undo '恢复开机启动项' {
            param($o)
            if ($null -eq $o) { Remove-ItemProperty -LiteralPath $RunKey -Name $RunValue -ErrorAction SilentlyContinue }
            else { Set-ItemProperty -LiteralPath $RunKey -Name $RunValue -Value $o }
        } @(, $old)
        Set-ItemProperty -LiteralPath $RunKey -Name $RunValue -Value ('"{0}"' -f $SrvExe)
    }

    Invoke-Step '在开始菜单添加“Pyn 设置”和“卸载 Pyn”' -Detail @($StartMenuDir) {
        if (-not (Test-Path -LiteralPath $StartMenuDir)) {
            New-Item -ItemType Directory -Path $StartMenuDir -Force | Out-Null
            Add-Undo '删除开始菜单里的 Pyn 文件夹' { param($p) Remove-DirOrSchedule $p } @($StartMenuDir)
        }
        $links = @(
            @{ Name = 'Pyn 设置.lnk'; Target = $SettingsExe; Args = ''; Desc = 'Pyn 外观与输入设置' },
            @{ Name = '卸载 Pyn.lnk'; Target = $PowerShellExe; Args = $UninstallArgs; Desc = '卸载 Pyn 输入法' })
        foreach ($l in $links) {
            $lnkPath = [IO.Path]::Combine($StartMenuDir, $l.Name)
            if (-not (Test-Path -LiteralPath $lnkPath)) {
                Add-Undo "删除快捷方式 $($l.Name)" { param($p) Remove-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue } @($lnkPath)
            }
            New-Shortcut $lnkPath $l.Target $l.Args $InstallDir "$SettingsExe,0" $l.Desc
        }
    }

    Invoke-Step '写入“应用和功能”里的卸载信息' -Detail @($UninstallKey.Replace('HKLM:\', 'HKLM\')) {
        $snapshot = Get-RegistrySnapshot $UninstallKey
        Add-Undo '恢复“应用和功能”里的卸载信息' { param($s) Restore-RegistrySnapshot $UninstallKey $s } @(, $snapshot)
        $sizeKb = 0
        foreach ($rel in $Payload) { $sizeKb += [int][Math]::Ceiling((Get-Item -LiteralPath ([IO.Path]::Combine($InstallDir, $rel))).Length / 1KB) }
        $values = [ordered]@{
            DisplayName          = @('String', 'Pyn 输入法')
            DisplayVersion       = @('String', $(if ($PackageVersion) { $PackageVersion } else { '' }))
            Publisher            = @('String', 'Pyn')
            InstallLocation      = @('String', $InstallDir)
            DisplayIcon          = @('String', "$SettingsExe,0")
            UninstallString      = @('String', ('"{0}" {1}' -f $PowerShellExe, $UninstallArgs))
            QuietUninstallString = @('String', ('"{0}" {1} -Quiet' -f $PowerShellExe, $UninstallArgs))
            URLInfoAbout         = @('String', $ProjectUrl)
            InstallDate          = @('String', (Get-Date -Format 'yyyyMMdd'))
            EstimatedSize        = @('DWord', $sizeKb)
            NoModify             = @('DWord', 1)
            NoRepair             = @('DWord', 1)
        }
        New-Item -Path $UninstallKey -Force | Out-Null
        foreach ($name in $values.Keys) {
            if ('' -eq [string]$values[$name][1]) { continue }
            New-ItemProperty -LiteralPath $UninstallKey -Name $name -PropertyType $values[$name][0] `
                -Value $values[$name][1] -Force | Out-Null
        }
    }

    Invoke-Step '检查注册结果' {
        $p64 = Get-RegisteredDllPath 'Registry64'
        if (-not $p64 -or ([IO.Path]::GetFullPath($p64) -ine $Dll64)) { throw "64 位组件的注册信息不对（$p64）。" }
        if (Test-Path -LiteralPath $Reg32) {
            $p86 = Get-RegisteredDllPath 'Registry32'
            if (-not $p86 -or ([IO.Path]::GetFullPath($p86) -ine $Dll86)) { throw "32 位组件的注册信息不对（$p86）。" }
        }
        if (-not (Test-Path -LiteralPath "HKLM:\SOFTWARE\Microsoft\CTF\TIP\$Clsid")) { throw '系统里没有找到 Pyn 的输入法配置。' }
    }
} catch {
    $failure = $_
}

if ($failure) {
    Write-Host ''
    Write-Host "安装失败：$($failure.Exception.Message)" -ForegroundColor Red
    Write-Host ($failure.InvocationInfo.PositionMessage) -ForegroundColor DarkGray
    Invoke-Rollback
    Write-Host ''
    if ($script:RollbackErrors -gt 0) {
        Write-Host "有 $($script:RollbackErrors) 项改动没能撤销，详情见日志。可以再运行一次安装，或运行 uninstall.cmd 清理。" -ForegroundColor Red
    } else {
        Write-Host '本次安装做的改动都已撤销，电脑恢复到安装前的状态。' -ForegroundColor Yellow
    }
    if ($transcribing) { Write-Host "日志：$LogPath" }
    Wait-AnyKey '按任意键退出…'
    Exit-Installer $(if ($script:RollbackErrors -gt 0) { 3 } else { 2 })
}

if ($DryRun) {
    Write-Host ''
    Write-Host 'DryRun 结束：上面是实际安装会执行的步骤，没有改动任何东西。' -ForegroundColor Green
    Exit-Installer 0
}

# ---------------------------------------------------------------- 收尾（安装已成功，失败只提示）

foreach ($b in $script:Backups) {
    try { $null = Remove-OrSchedule $b } catch { Write-Warning "没能删除旧文件 $b：$($_.Exception.Message)" }
}
foreach ($l in @($LegacyShortcut)) {
    try { Remove-Item -LiteralPath $l -Force -ErrorAction SilentlyContinue } catch { }
}

Write-Host ''
if ($WasRegistered) {
    if ($InstalledVersion -and $PackageVersion -and ($InstalledVersion -ne $PackageVersion)) {
        Write-Host "Pyn 已从 $InstalledVersion 升级到 $PackageVersion。" -ForegroundColor Green
    } else {
        Write-Host ('Pyn {0} 已重新安装。' -f $PackageVersion).Replace('  ', ' ') -ForegroundColor Green
    }
    Write-Host '默认输入法设置保持不变。已经打开的程序重新打开后会用上新版本。'
} else {
    Write-Host ('Pyn {0} 安装完成。' -f $PackageVersion).Replace('  ', ' ') -ForegroundColor Green
    if ($script:DefaultSet) {
        Write-Host '已把 Pyn 设为默认中文输入法，可以在 设置 > 时间和语言 > 语言和区域 里修改；卸载时会恢复原来的默认输入法。' -ForegroundColor Yellow
    } else {
        Write-Host 'Pyn 已加到中文输入法列表，但没能设为默认输入法；可以在 设置 > 时间和语言 > 语言和区域 里手动设置。' -ForegroundColor Yellow
    }
    Write-Host '按 Win+空格 切换输入法；开始菜单里的“Pyn 设置”可以调整外观和选项。'
    Write-Host '已经打开的程序如果没出现 Pyn，重新打开一下就行。'
    Write-Host '卸载：设置 > 应用 > 已安装的应用 里的“Pyn 输入法”，或开始菜单里的“卸载 Pyn”。'
}
if ($script:RebootPending -gt 0) {
    Write-Host "有 $($script:RebootPending) 个旧文件正被已打开的程序使用，下次重启电脑时会自动删除。"
}
Write-Host "日志：$LogPath" -ForegroundColor DarkGray
if (-not $NoPause) { Wait-AnyKey }
Exit-Installer 0
