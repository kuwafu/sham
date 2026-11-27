#Requires -Version 5.1
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()

function Invoke-HiddenProcess {
    param(
        [string]$FilePath,
        [string]$Arguments = "",
        [int]$TimeoutMs = 5000
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = $Arguments
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    if (-not $proc.WaitForExit($TimeoutMs)) {
        try { $proc.Kill() } catch {}
    }
}

try {
    $InstallDir = "C:\dev\sham"

    $confirm = [System.Windows.Forms.MessageBox]::Show(
        "SHAM の常駐タスクとプログラムファイルを削除しますか？`r`n※SHAM / SHAM_trash 内のユーザーデータは保護され残ります。",
        "SHAM アンインストール",
        [System.Windows.Forms.MessageBoxButtons]::YesNo,
        [System.Windows.Forms.MessageBoxIcon]::Question
    )

    if ($confirm -ne [System.Windows.Forms.DialogResult]::Yes) {
        exit 0
    }

    # 1. デーモンの安全停止
    $ctlExe = Join-Path $InstallDir "shamctl.exe"
    if (Test-Path $ctlExe) {
        try {
            Invoke-HiddenProcess -FilePath $ctlExe -Arguments "shutdown" -TimeoutMs 5000
            Start-Sleep -Seconds 2
        } catch {}
    }
    Get-Process -Name "shamd" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue

    # 2. タスクスケジューラ登録の削除
    Unregister-ScheduledTask -TaskName "SHAM-Daemon" -Confirm:$false -ErrorAction SilentlyContinue

    # 3. 環境変数 SHAM_SMB_PASSWORD の削除 & ユーザー PATH からの除去
    [Environment]::SetEnvironmentVariable("SHAM_SMB_PASSWORD", $null, "User")
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not [string]::IsNullOrWhiteSpace($userPath)) {
        $filtered = @(
            $userPath -split ';' |
            Where-Object {
                (-not [string]::IsNullOrWhiteSpace($_)) -and
                (-not $_.TrimEnd('\').Equals($InstallDir.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase))
            }
        )
        [Environment]::SetEnvironmentVariable("Path", ($filtered -join ';'), "User")
    }

    # 4. C:\dev\sham の削除 (カレントディレクトリによるロックを回避)
    Set-Location -Path $env:TEMP
    if (Test-Path $InstallDir) {
        Remove-Item -Path $InstallDir -Recurse -Force -ErrorAction SilentlyContinue
    }

    [System.Windows.Forms.MessageBox]::Show(
        "SHAM のアンインストールが完了しました。`r`n（ユーザーデータ保護のため SHAM / SHAM_trash フォルダは残しています）",
        "SHAM アンインストール完了",
        [System.Windows.Forms.MessageBoxButtons]::OK,
        [System.Windows.Forms.MessageBoxIcon]::Information
    ) | Out-Null
} catch {
    [System.Windows.Forms.MessageBox]::Show(
        "アンインストール中にエラーが発生しました。`r`n`r`n$($_.Exception.ToString())",
        "SHAM アンインストール エラー",
        [System.Windows.Forms.MessageBoxButtons]::OK,
        [System.Windows.Forms.MessageBoxIcon]::Error
    ) | Out-Null
    exit 1
}
