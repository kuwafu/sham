#Requires -Version 5.1
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()

function Show-ErrorBox {
    param(
        [string]$Message,
        [string]$Title = "SHAM セットアップ エラー"
    )
    [System.Windows.Forms.MessageBox]::Show(
        $Message,
        $Title,
        [System.Windows.Forms.MessageBoxButtons]::OK,
        [System.Windows.Forms.MessageBoxIcon]::Error
    ) | Out-Null
}

function Invoke-HiddenProcess {
    param(
        [string]$FilePath,
        [string]$Arguments = "",
        [int]$TimeoutMs = 10000
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = $Arguments
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $psi.StandardErrorEncoding = [System.Text.Encoding]::UTF8

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()

    $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
    $stderrTask = $proc.StandardError.ReadToEndAsync()

    $elapsed = 0
    while (-not $proc.HasExited -and $elapsed -lt $TimeoutMs) {
        [System.Windows.Forms.Application]::DoEvents()
        Start-Sleep -Milliseconds 50
        $elapsed += 50
    }

    if (-not $proc.HasExited) {
        try { $proc.Kill() } catch {}
        return [PSCustomObject]@{
            ExitCode = -1
            StdOut   = ""
            StdErr   = "Timed out after ${TimeoutMs}ms"
        }
    }

    $proc.WaitForExit()
    $outText = ""
    $errText = ""
    try { $outText = $stdoutTask.GetAwaiter().GetResult() } catch {}
    try { $errText = $stderrTask.GetAwaiter().GetResult() } catch {}

    return [PSCustomObject]@{
        ExitCode = $proc.ExitCode
        StdOut   = $outText.Trim()
        StdErr   = $errText.Trim()
    }
}

function Wait-WithEvents {
    param([int]$Milliseconds)
    $elapsed = 0
    while ($elapsed -lt $Milliseconds) {
        [System.Windows.Forms.Application]::DoEvents()
        Start-Sleep -Milliseconds 50
        $elapsed += 50
    }
}

function Escape-TomlString {
    param([string]$Value)
    return $Value.Replace('\', '\\').Replace('"', '\"')
}

function Copy-FileWithOldFallback {
    param(
        [string]$SourcePath,
        [string]$DestPath
    )
    try {
        Copy-Item -Path $SourcePath -Destination $DestPath -Force
    } catch {
        $oldPath = "$DestPath.old"
        if (Test-Path $oldPath) {
            Remove-Item -Path $oldPath -Force -ErrorAction SilentlyContinue
        }
        if (Test-Path $DestPath) {
            Move-Item -Path $DestPath -Destination $oldPath -Force
        }
        Copy-Item -Path $SourcePath -Destination $DestPath -Force
    }
}

try {
    $script:ScriptDir = $PSScriptRoot
    if ([string]::IsNullOrWhiteSpace($script:ScriptDir)) {
        $script:ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
    }
    $script:InstallDir = "C:\dev\sham"
    $script:ConfigPath = Join-Path $script:InstallDir "config.smb.toml"
    $script:DefaultMount = Join-Path $env:USERPROFILE "SHAM"
    $script:DefaultTrash = Join-Path $env:USERPROFILE "SHAM_trash"
    $script:HasExistingConfig = Test-Path $script:ConfigPath
    $script:IsInstalling = $false
    $script:InstallSucceeded = $false
    $script:LastRunWasBinaryOnly = $false
    $script:FinalMountDir = $script:DefaultMount
    $script:FinalTrashDir = $script:DefaultTrash

    # 同梱バイナリからバージョン文字列を取得（取得できなければ "SHAM" 表記）
    $script:AppLabel = "SHAM"
    $bundledCtl = Join-Path $script:ScriptDir "shamctl.exe"
    if (Test-Path $bundledCtl) {
        try {
            $verRes = Invoke-HiddenProcess -FilePath $bundledCtl -Arguments "--version" -TimeoutMs 3000
            if ($verRes.ExitCode -eq 0 -and $verRes.StdOut -match '(\d+\.\d+\.\d+[^\s]*)') {
                $script:AppLabel = "SHAM v$($Matches[1])"
            }
        } catch {}
    }

    # 既存設定の読み込み
    $curHost = "100.73.125.89"
    $curPort = "445"
    $curShare = "shamtest"
    $curUser = "admin"
    $curMount = $script:DefaultMount
    $curTrash = $script:DefaultTrash
    $curLogDir = Join-Path $script:InstallDir "logs"

    if ($script:HasExistingConfig) {
        try {
            $raw = Get-Content -Path $script:ConfigPath -Raw -Encoding UTF8
            if ($raw -match '(?m)^host\s*=\s*"([^"]*)"')        { $curHost   = $Matches[1] }
            if ($raw -match '(?m)^port\s*=\s*(\d+)')            { $curPort   = $Matches[1] }
            if ($raw -match '(?m)^share\s*=\s*"([^"]*)"')       { $curShare  = $Matches[1] }
            if ($raw -match '(?m)^username\s*=\s*"([^"]*)"')    { $curUser   = $Matches[1] }
            if ($raw -match '(?m)^mount_point\s*=\s*"([^"]*)"') { $curMount  = $Matches[1] -replace '\\\\', '\' }
            if ($raw -match '(?m)^trash_dir\s*=\s*"([^"]*)"')   { $curTrash  = $Matches[1] -replace '\\\\', '\' }
            if ($raw -match '(?m)^log_dir\s*=\s*"([^"]*)"')     { $curLogDir = $Matches[1] -replace '\\\\', '\' }
        } catch {
            # 既存設定が破損している場合は既定値を使用
        }
    }
    $script:ExistingMount = $curMount
    $script:ExistingTrash = $curTrash
    $script:ExistingLogDir = $curLogDir

    $existingPw = [Environment]::GetEnvironmentVariable("SHAM_SMB_PASSWORD", "User")
    if ($null -eq $existingPw) { $existingPw = "" }

    # --- メインフォーム ---
    $formHeight = if ($script:HasExistingConfig) { 560 } else { 490 }
    $script:Form = New-Object System.Windows.Forms.Form
    $script:Form.Text = "$($script:AppLabel) セットアップウィザード"
    $script:Form.ClientSize = New-Object System.Drawing.Size(600, $formHeight)
    $script:Form.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::FixedDialog
    $script:Form.MaximizeBox = $false
    $script:Form.MinimizeBox = $true
    $script:Form.StartPosition = [System.Windows.Forms.FormStartPosition]::CenterScreen
    $script:Form.AutoScaleMode = [System.Windows.Forms.AutoScaleMode]::Font
    $script:Form.Font = New-Object System.Drawing.Font("Yu Gothic UI", 9)
    $script:Form.BackColor = [System.Drawing.Color]::White

    # --- 上部ヘッダー帯 ---
    $headerPanel = New-Object System.Windows.Forms.Panel
    $headerPanel.Dock = [System.Windows.Forms.DockStyle]::Top
    $headerPanel.Height = 74
    $headerPanel.BackColor = [System.Drawing.Color]::FromArgb(24, 58, 96)

    $script:LblHeaderTitle = New-Object System.Windows.Forms.Label
    $script:LblHeaderTitle.Text = "$($script:AppLabel) セットアップ"
    $script:LblHeaderTitle.Font = New-Object System.Drawing.Font("Yu Gothic UI", 13, [System.Drawing.FontStyle]::Bold)
    $script:LblHeaderTitle.ForeColor = [System.Drawing.Color]::White
    $script:LblHeaderTitle.Location = New-Object System.Drawing.Point(20, 12)
    $script:LblHeaderTitle.AutoSize = $true
    $headerPanel.Controls.Add($script:LblHeaderTitle)

    $script:LblHeaderSub = New-Object System.Windows.Forms.Label
    $script:LblHeaderSub.Text = "ステップ 1 / 3 : SMB 接続先とローカルフォルダを設定します"
    $script:LblHeaderSub.Font = New-Object System.Drawing.Font("Yu Gothic UI", 9)
    $script:LblHeaderSub.ForeColor = [System.Drawing.Color]::FromArgb(210, 226, 244)
    $script:LblHeaderSub.Location = New-Object System.Drawing.Point(22, 44)
    $script:LblHeaderSub.AutoSize = $true
    $headerPanel.Controls.Add($script:LblHeaderSub)

    # --- 下部ナビゲーション帯 ---
    $footerPanel = New-Object System.Windows.Forms.Panel
    $footerPanel.Dock = [System.Windows.Forms.DockStyle]::Bottom
    $footerPanel.Height = 56
    $footerPanel.BackColor = [System.Drawing.Color]::FromArgb(243, 244, 246)

    $footerBorder = New-Object System.Windows.Forms.Panel
    $footerBorder.Dock = [System.Windows.Forms.DockStyle]::Top
    $footerBorder.Height = 1
    $footerBorder.BackColor = [System.Drawing.Color]::FromArgb(216, 220, 226)
    $footerPanel.Controls.Add($footerBorder)

    $script:BtnBack = New-Object System.Windows.Forms.Button
    $script:BtnBack.Text = "< 戻る"
    $script:BtnBack.Size = New-Object System.Drawing.Size(100, 32)
    $script:BtnBack.Location = New-Object System.Drawing.Point(244, 13)
    $script:BtnBack.Visible = $false
    $footerPanel.Controls.Add($script:BtnBack)

    $script:BtnPrimary = New-Object System.Windows.Forms.Button
    $script:BtnPrimary.Text = "インストール開始 >"
    $script:BtnPrimary.Size = New-Object System.Drawing.Size(148, 32)
    $script:BtnPrimary.Location = New-Object System.Drawing.Point(344, 13)
    $script:BtnPrimary.BackColor = [System.Drawing.Color]::FromArgb(24, 90, 168)
    $script:BtnPrimary.ForeColor = [System.Drawing.Color]::White
    $script:BtnPrimary.FlatStyle = [System.Windows.Forms.FlatStyle]::Flat
    $script:BtnPrimary.FlatAppearance.BorderSize = 0
    $footerPanel.Controls.Add($script:BtnPrimary)

    $script:BtnCancel = New-Object System.Windows.Forms.Button
    $script:BtnCancel.Text = "キャンセル"
    $script:BtnCancel.Size = New-Object System.Drawing.Size(88, 32)
    $script:BtnCancel.Location = New-Object System.Drawing.Point(500, 13)
    $footerPanel.Controls.Add($script:BtnCancel)

    # --- 中央コンテンツコンテナ ---
    $contentHost = New-Object System.Windows.Forms.Panel
    $contentHost.Dock = [System.Windows.Forms.DockStyle]::Fill
    $contentHost.BackColor = [System.Drawing.Color]::White

    # ==========================================================
    # ページ 1: モード選択（既存設定あり時）および接続先とフォルダ設定
    # ==========================================================
    $script:PanelPage1 = New-Object System.Windows.Forms.Panel
    $script:PanelPage1.Dock = [System.Windows.Forms.DockStyle]::Fill
    $script:PanelPage1.Padding = New-Object System.Windows.Forms.Padding(20)

    $script:RadioUpgradeOnly = $null
    $script:RadioFullSetup = $null
    $yOffset = 0

    if ($script:HasExistingConfig) {
        $modeBox = New-Object System.Windows.Forms.GroupBox
        $modeBox.Text = "既存の SHAM 設定が見つかりました（更新モード選択）"
        $modeBox.Location = New-Object System.Drawing.Point(22, 10)
        $modeBox.Size = New-Object System.Drawing.Size(548, 78)
        $modeBox.ForeColor = [System.Drawing.Color]::FromArgb(24, 58, 96)

        $script:RadioUpgradeOnly = New-Object System.Windows.Forms.RadioButton
        $script:RadioUpgradeOnly.Text = "既存の設定を維持したままバイナリのみ上書き更新する（推奨）"
        $script:RadioUpgradeOnly.Location = New-Object System.Drawing.Point(16, 22)
        $script:RadioUpgradeOnly.AutoSize = $true
        $script:RadioUpgradeOnly.Checked = $true
        $script:RadioUpgradeOnly.ForeColor = [System.Drawing.Color]::FromArgb(30, 35, 42)
        $modeBox.Controls.Add($script:RadioUpgradeOnly)

        $script:RadioFullSetup = New-Object System.Windows.Forms.RadioButton
        $script:RadioFullSetup.Text = "接続設定を見直して再設定・インストールする"
        $script:RadioFullSetup.Location = New-Object System.Drawing.Point(16, 48)
        $script:RadioFullSetup.AutoSize = $true
        $script:RadioFullSetup.Checked = $false
        $script:RadioFullSetup.ForeColor = [System.Drawing.Color]::FromArgb(30, 35, 42)
        $modeBox.Controls.Add($script:RadioFullSetup)

        $script:PanelPage1.Controls.Add($modeBox)
        $yOffset = 84
    }

    $script:LblIntro1 = New-Object System.Windows.Forms.Label
    $script:LblIntro1.Text = "SMB サーバーの接続情報とマウント先フォルダを入力してください。"
    $script:LblIntro1.Location = New-Object System.Drawing.Point(22, (14 + $yOffset))
    $script:LblIntro1.AutoSize = $true
    $script:LblIntro1.ForeColor = [System.Drawing.Color]::FromArgb(60, 65, 72)
    $script:PanelPage1.Controls.Add($script:LblIntro1)

    $labelX = 22
    $inputX = 148
    $fullW = 420
    $rowY = 46 + $yOffset
    $rowStep = 38

    function Add-FieldLabel {
        param([string]$Text, [int]$Y)
        $lbl = New-Object System.Windows.Forms.Label
        $lbl.Text = $Text
        $lbl.Location = New-Object System.Drawing.Point($labelX, ($Y + 4))
        $lbl.Size = New-Object System.Drawing.Size(120, 22)
        $script:PanelPage1.Controls.Add($lbl)
    }

    # SMB Host & Port
    Add-FieldLabel -Text "SMB Host:" -Y $rowY
    $script:TxtHost = New-Object System.Windows.Forms.TextBox
    $script:TxtHost.Location = New-Object System.Drawing.Point($inputX, $rowY)
    $script:TxtHost.Size = New-Object System.Drawing.Size(265, 25)
    $script:TxtHost.Text = $curHost
    $script:PanelPage1.Controls.Add($script:TxtHost)

    $lblPort = New-Object System.Windows.Forms.Label
    $lblPort.Text = "Port:"
    $lblPort.Location = New-Object System.Drawing.Point(425, ($rowY + 4))
    $lblPort.Size = New-Object System.Drawing.Size(42, 22)
    $script:PanelPage1.Controls.Add($lblPort)

    $script:TxtPort = New-Object System.Windows.Forms.TextBox
    $script:TxtPort.Location = New-Object System.Drawing.Point(470, $rowY)
    $script:TxtPort.Size = New-Object System.Drawing.Size(98, 25)
    $script:TxtPort.Text = $curPort
    $script:PanelPage1.Controls.Add($script:TxtPort)

    # SMB Share
    $rowY += $rowStep
    Add-FieldLabel -Text "SMB Share:" -Y $rowY
    $script:TxtShare = New-Object System.Windows.Forms.TextBox
    $script:TxtShare.Location = New-Object System.Drawing.Point($inputX, $rowY)
    $script:TxtShare.Size = New-Object System.Drawing.Size($fullW, 25)
    $script:TxtShare.Text = $curShare
    $script:PanelPage1.Controls.Add($script:TxtShare)

    # SMB Username
    $rowY += $rowStep
    Add-FieldLabel -Text "SMB Username:" -Y $rowY
    $script:TxtUser = New-Object System.Windows.Forms.TextBox
    $script:TxtUser.Location = New-Object System.Drawing.Point($inputX, $rowY)
    $script:TxtUser.Size = New-Object System.Drawing.Size($fullW, 25)
    $script:TxtUser.Text = $curUser
    $script:PanelPage1.Controls.Add($script:TxtUser)

    # SMB Password + 表示チェックボックス
    $rowY += $rowStep
    Add-FieldLabel -Text "SMB Password:" -Y $rowY
    $script:TxtPassword = New-Object System.Windows.Forms.TextBox
    $script:TxtPassword.Location = New-Object System.Drawing.Point($inputX, $rowY)
    $script:TxtPassword.Size = New-Object System.Drawing.Size(345, 25)
    $script:TxtPassword.UseSystemPasswordChar = $true
    $script:TxtPassword.Text = $existingPw
    $script:PanelPage1.Controls.Add($script:TxtPassword)

    $script:ChkShowPw = New-Object System.Windows.Forms.CheckBox
    $script:ChkShowPw.Text = "表示"
    $script:ChkShowPw.Location = New-Object System.Drawing.Point(502, ($rowY + 2))
    $script:ChkShowPw.AutoSize = $true
    $script:ChkShowPw.Add_CheckedChanged({
        $script:TxtPassword.UseSystemPasswordChar = -not $script:ChkShowPw.Checked
    })
    $script:PanelPage1.Controls.Add($script:ChkShowPw)

    # Mount Dir + 参照...
    $rowY += $rowStep
    Add-FieldLabel -Text "Mount Dir:" -Y $rowY
    $script:TxtMount = New-Object System.Windows.Forms.TextBox
    $script:TxtMount.Location = New-Object System.Drawing.Point($inputX, $rowY)
    $script:TxtMount.Size = New-Object System.Drawing.Size(335, 25)
    $script:TxtMount.Text = $curMount
    $script:PanelPage1.Controls.Add($script:TxtMount)

    $script:BtnBrowseMount = New-Object System.Windows.Forms.Button
    $script:BtnBrowseMount.Text = "参照..."
    $script:BtnBrowseMount.Location = New-Object System.Drawing.Point(490, ($rowY - 1))
    $script:BtnBrowseMount.Size = New-Object System.Drawing.Size(78, 27)
    $script:BtnBrowseMount.Add_Click({
        $dlg = New-Object System.Windows.Forms.FolderBrowserDialog
        $dlg.Description = "SHAM のマウント先フォルダを選択してください"
        $dlg.ShowNewFolderButton = $true
        $cur = $script:TxtMount.Text.Trim()
        if (-not [string]::IsNullOrWhiteSpace($cur)) {
            if (Test-Path $cur) {
                $dlg.SelectedPath = $cur
            } else {
                $parent = Split-Path -Parent $cur
                if (-not [string]::IsNullOrWhiteSpace($parent) -and (Test-Path $parent)) {
                    $dlg.SelectedPath = $parent
                }
            }
        }
        if ($dlg.ShowDialog($script:Form) -eq [System.Windows.Forms.DialogResult]::OK) {
            $script:TxtMount.Text = $dlg.SelectedPath
        }
        $dlg.Dispose()
    })
    $script:PanelPage1.Controls.Add($script:BtnBrowseMount)

    # Trash Dir + 参照...
    $rowY += $rowStep
    Add-FieldLabel -Text "Trash Dir:" -Y $rowY
    $script:TxtTrash = New-Object System.Windows.Forms.TextBox
    $script:TxtTrash.Location = New-Object System.Drawing.Point($inputX, $rowY)
    $script:TxtTrash.Size = New-Object System.Drawing.Size(335, 25)
    $script:TxtTrash.Text = $curTrash
    $script:PanelPage1.Controls.Add($script:TxtTrash)

    $script:BtnBrowseTrash = New-Object System.Windows.Forms.Button
    $script:BtnBrowseTrash.Text = "参照..."
    $script:BtnBrowseTrash.Location = New-Object System.Drawing.Point(490, ($rowY - 1))
    $script:BtnBrowseTrash.Size = New-Object System.Drawing.Size(78, 27)
    $script:BtnBrowseTrash.Add_Click({
        $dlg = New-Object System.Windows.Forms.FolderBrowserDialog
        $dlg.Description = "削除ファイルの退避先フォルダ (SHAM_trash) を選択してください"
        $dlg.ShowNewFolderButton = $true
        $cur = $script:TxtTrash.Text.Trim()
        if (-not [string]::IsNullOrWhiteSpace($cur)) {
            if (Test-Path $cur) {
                $dlg.SelectedPath = $cur
            } else {
                $parent = Split-Path -Parent $cur
                if (-not [string]::IsNullOrWhiteSpace($parent) -and (Test-Path $parent)) {
                    $dlg.SelectedPath = $parent
                }
            }
        }
        if ($dlg.ShowDialog($script:Form) -eq [System.Windows.Forms.DialogResult]::OK) {
            $script:TxtTrash.Text = $dlg.SelectedPath
        }
        $dlg.Dispose()
    })
    $script:PanelPage1.Controls.Add($script:BtnBrowseTrash)

    # 補足メモ
    $rowY += $rowStep + 4
    $script:LblNote1 = New-Object System.Windows.Forms.Label
    $script:LblNote1.Text = "※ インストール先: C:\dev\sham  /  ログオン時常駐タスク (SHAM-Daemon) を登録します。"
    $script:LblNote1.Location = New-Object System.Drawing.Point(22, $rowY)
    $script:LblNote1.Size = New-Object System.Drawing.Size(550, 34)
    $script:LblNote1.ForeColor = [System.Drawing.Color]::FromArgb(100, 108, 118)
    $script:PanelPage1.Controls.Add($script:LblNote1)

    # ==========================================================
    # ページ 2: インストール / 更新実行
    # ==========================================================
    $script:PanelPage2 = New-Object System.Windows.Forms.Panel
    $script:PanelPage2.Dock = [System.Windows.Forms.DockStyle]::Fill
    $script:PanelPage2.Visible = $false

    $script:LblProgressStatus = New-Object System.Windows.Forms.Label
    $script:LblProgressStatus.Text = "インストールを準備しています..."
    $script:LblProgressStatus.Location = New-Object System.Drawing.Point(22, 18)
    $script:LblProgressStatus.Size = New-Object System.Drawing.Size(556, 22)
    $script:LblProgressStatus.Font = New-Object System.Drawing.Font("Yu Gothic UI", 9.5, [System.Drawing.FontStyle]::Bold)
    $script:PanelPage2.Controls.Add($script:LblProgressStatus)

    $script:ProgressBar = New-Object System.Windows.Forms.ProgressBar
    $script:ProgressBar.Location = New-Object System.Drawing.Point(22, 46)
    $script:ProgressBar.Size = New-Object System.Drawing.Size(556, 24)
    $script:ProgressBar.Minimum = 0
    $script:ProgressBar.Maximum = 100
    $script:ProgressBar.Value = 0
    $script:ProgressBar.Style = [System.Windows.Forms.ProgressBarStyle]::Continuous
    $script:PanelPage2.Controls.Add($script:ProgressBar)

    $script:TxtLog = New-Object System.Windows.Forms.TextBox
    $script:TxtLog.Location = New-Object System.Drawing.Point(22, 84)
    $script:TxtLog.Size = New-Object System.Drawing.Size(556, 286)
    $script:TxtLog.Multiline = $true
    $script:TxtLog.ReadOnly = $true
    $script:TxtLog.ScrollBars = [System.Windows.Forms.ScrollBars]::Vertical
    $script:TxtLog.BackColor = [System.Drawing.Color]::FromArgb(248, 250, 252)
    $script:TxtLog.Font = New-Object System.Drawing.Font("Consolas", 9)
    $script:PanelPage2.Controls.Add($script:TxtLog)

    # ==========================================================
    # ページ 3: セットアップ完了
    # ==========================================================
    $script:PanelPage3 = New-Object System.Windows.Forms.Panel
    $script:PanelPage3.Dock = [System.Windows.Forms.DockStyle]::Fill
    $script:PanelPage3.Visible = $false

    $script:LblDoneTitle = New-Object System.Windows.Forms.Label
    $script:LblDoneTitle.Text = "SHAM のセットアップが完了しました！"
    $script:LblDoneTitle.Font = New-Object System.Drawing.Font("Yu Gothic UI", 12, [System.Drawing.FontStyle]::Bold)
    $script:LblDoneTitle.ForeColor = [System.Drawing.Color]::FromArgb(18, 118, 62)
    $script:LblDoneTitle.Location = New-Object System.Drawing.Point(24, 22)
    $script:LblDoneTitle.AutoSize = $true
    $script:PanelPage3.Controls.Add($script:LblDoneTitle)

    $lblDoneDesc = New-Object System.Windows.Forms.Label
    $lblDoneDesc.Text = "SHAM デーモンはバックグラウンドで起動し、次回ログオン時にも自動で開始されます。"
    $lblDoneDesc.Location = New-Object System.Drawing.Point(24, 54)
    $lblDoneDesc.Size = New-Object System.Drawing.Size(550, 24)
    $lblDoneDesc.ForeColor = [System.Drawing.Color]::FromArgb(60, 65, 72)
    $script:PanelPage3.Controls.Add($lblDoneDesc)

    $summaryBox = New-Object System.Windows.Forms.GroupBox
    $summaryBox.Text = "インストール情報"
    $summaryBox.Location = New-Object System.Drawing.Point(24, 92)
    $summaryBox.Size = New-Object System.Drawing.Size(550, 198)

    $script:LblSummary = New-Object System.Windows.Forms.Label
    $script:LblSummary.Location = New-Object System.Drawing.Point(16, 26)
    $script:LblSummary.Size = New-Object System.Drawing.Size(518, 158)
    $script:LblSummary.Font = New-Object System.Drawing.Font("Yu Gothic UI", 9.5)
    $summaryBox.Controls.Add($script:LblSummary)
    $script:PanelPage3.Controls.Add($summaryBox)

    $script:ChkOpenExplorer = New-Object System.Windows.Forms.CheckBox
    $script:ChkOpenExplorer.Text = "完了後にマウントフォルダをエクスプローラーで開く"
    $script:ChkOpenExplorer.Location = New-Object System.Drawing.Point(26, 308)
    $script:ChkOpenExplorer.AutoSize = $true
    $script:ChkOpenExplorer.Checked = $true
    $script:PanelPage3.Controls.Add($script:ChkOpenExplorer)

    # コントロール追加順序（Dock のため Fill を先、Top/Bottom を後）
    $contentHost.Controls.Add($script:PanelPage1)
    $contentHost.Controls.Add($script:PanelPage2)
    $contentHost.Controls.Add($script:PanelPage3)
    $script:Form.Controls.Add($contentHost)
    $script:Form.Controls.Add($headerPanel)
    $script:Form.Controls.Add($footerPanel)

    # --- ヘルパー ---
    function Is-BinaryOnlyUpdateSelected {
        return ($script:HasExistingConfig -and ($null -ne $script:RadioUpgradeOnly) -and $script:RadioUpgradeOnly.Checked)
    }

    function Update-ModeUI {
        $binaryOnly = Is-BinaryOnlyUpdateSelected
        $fieldsEnabled = -not $binaryOnly

        $script:TxtHost.Enabled = $fieldsEnabled
        $script:TxtPort.Enabled = $fieldsEnabled
        $script:TxtShare.Enabled = $fieldsEnabled
        $script:TxtUser.Enabled = $fieldsEnabled
        $script:TxtPassword.Enabled = $fieldsEnabled
        $script:ChkShowPw.Enabled = $fieldsEnabled
        $script:TxtMount.Enabled = $fieldsEnabled
        $script:TxtTrash.Enabled = $fieldsEnabled
        $script:BtnBrowseMount.Enabled = $fieldsEnabled
        $script:BtnBrowseTrash.Enabled = $fieldsEnabled

        if ($binaryOnly) {
            $script:LblIntro1.Text = "既存の config.smb.toml と環境変数を維持したまま、バイナリのみ上書き更新します。"
            $script:LblNote1.Text = "※ 現在の設定 (C:\dev\sham\config.smb.toml) は変更せず、shamd.exe / shamctl.exe のみを更新します。"
            if ($script:CurrentStep -eq 1) {
                $script:LblHeaderSub.Text = "ステップ 1 / 3 : 既存設定を維持したままバイナリのみ上書き更新します"
                $script:BtnPrimary.Text = "上書き更新を開始 >"
            }
        } else {
            $script:LblIntro1.Text = "SMB サーバーの接続情報とマウント先フォルダを入力してください。"
            $script:LblNote1.Text = "※ インストール先: C:\dev\sham  /  ログオン時常駐タスク (SHAM-Daemon) を登録します。"
            if ($script:CurrentStep -eq 1) {
                $script:LblHeaderSub.Text = "ステップ 1 / 3 : SMB 接続先とローカルフォルダを設定します"
                $script:BtnPrimary.Text = "インストール開始 >"
            }
        }
    }

    if ($script:HasExistingConfig) {
        $script:RadioUpgradeOnly.Add_CheckedChanged({ Update-ModeUI })
        $script:RadioFullSetup.Add_CheckedChanged({ Update-ModeUI })
    }

    function Set-StepUI {
        param([int]$Step)
        $script:CurrentStep = $Step
        $script:PanelPage1.Visible = ($Step -eq 1)
        $script:PanelPage2.Visible = ($Step -eq 2)
        $script:PanelPage3.Visible = ($Step -eq 3)

        if ($Step -eq 1) {
            $script:BtnBack.Visible = $false
            $script:BtnPrimary.Size = New-Object System.Drawing.Size(148, 32)
            $script:BtnPrimary.Location = New-Object System.Drawing.Point(344, 13)
            $script:BtnPrimary.BackColor = [System.Drawing.Color]::FromArgb(24, 90, 168)
            $script:BtnPrimary.Enabled = $true
            $script:BtnPrimary.Visible = $true
            $script:BtnCancel.Text = "キャンセル"
            $script:BtnCancel.Enabled = $true
            $script:BtnCancel.Visible = $true
            $script:Form.AcceptButton = $script:BtnPrimary
            $script:Form.CancelButton = $script:BtnCancel
            Update-ModeUI
        } elseif ($Step -eq 2) {
            $actionWord = if ($script:LastRunWasBinaryOnly) { "上書き更新" } else { "インストール" }
            $script:LblHeaderSub.Text = "ステップ 2 / 3 : ${actionWord}を実行しています..."
            $script:BtnBack.Visible = $false
            $script:BtnPrimary.Text = "${actionWord}中..."
            $script:BtnPrimary.Size = New-Object System.Drawing.Size(148, 32)
            $script:BtnPrimary.Location = New-Object System.Drawing.Point(344, 13)
            $script:BtnPrimary.BackColor = [System.Drawing.Color]::FromArgb(160, 174, 192)
            $script:BtnPrimary.Enabled = $false
            $script:BtnPrimary.Visible = $true
            $script:BtnCancel.Text = "キャンセル"
            $script:BtnCancel.Enabled = $false
            $script:BtnCancel.Visible = $true
            $script:Form.AcceptButton = $null
            $script:Form.CancelButton = $null
        } elseif ($Step -eq 3) {
            if ($script:LastRunWasBinaryOnly) {
                $script:LblHeaderSub.Text = "ステップ 3 / 3 : 上書き更新が完了しました"
                $script:LblDoneTitle.Text = "SHAM の上書き更新が完了しました！"
            } else {
                $script:LblHeaderSub.Text = "ステップ 3 / 3 : セットアップが完了しました"
                $script:LblDoneTitle.Text = "SHAM のセットアップが完了しました！"
            }
            $script:BtnBack.Visible = $false
            $script:BtnPrimary.Text = "完了"
            $script:BtnPrimary.Size = New-Object System.Drawing.Size(110, 32)
            $script:BtnPrimary.Location = New-Object System.Drawing.Point(478, 13)
            $script:BtnPrimary.BackColor = [System.Drawing.Color]::FromArgb(24, 90, 168)
            $script:BtnPrimary.Enabled = $true
            $script:BtnPrimary.Visible = $true
            $script:BtnCancel.Visible = $false
            $script:Form.AcceptButton = $script:BtnPrimary
            $script:Form.CancelButton = $null
        }
        [System.Windows.Forms.Application]::DoEvents()
    }

    function Append-Log {
        param([string]$Message)
        $ts = (Get-Date).ToString("HH:mm:ss")
        $script:TxtLog.AppendText("[$ts] $Message`r`n")
        $script:TxtLog.SelectionStart = $script:TxtLog.TextLength
        $script:TxtLog.ScrollToCaret()
        [System.Windows.Forms.Application]::DoEvents()
    }

    function Update-Progress {
        param([int]$Percent, [string]$Status)
        if ($Percent -lt 0) { $Percent = 0 }
        if ($Percent -gt 100) { $Percent = 100 }
        $script:ProgressBar.Value = $Percent
        $script:LblProgressStatus.Text = $Status
        [System.Windows.Forms.Application]::DoEvents()
    }

    function Run-Installation {
        $binaryOnly = Is-BinaryOnlyUpdateSelected
        $script:LastRunWasBinaryOnly = $binaryOnly

        $inHost  = $script:TxtHost.Text.Trim()
        $inPort  = $script:TxtPort.Text.Trim()
        $inShare = $script:TxtShare.Text.Trim()
        $inUser  = $script:TxtUser.Text.Trim()
        $inPw    = $script:TxtPassword.Text
        $inMount = if ($binaryOnly) { $script:ExistingMount } else { $script:TxtMount.Text.Trim().TrimEnd('\') }
        $inTrash = if ($binaryOnly) { $script:ExistingTrash } else { $script:TxtTrash.Text.Trim().TrimEnd('\') }
        $portNum = 445

        if (-not $binaryOnly) {
            # 入力チェック（新規インストール・再設定時のみ）
            if ([string]::IsNullOrWhiteSpace($inHost)) {
                Show-ErrorBox "SMB Host を入力してください。" "入力エラー"
                return
            }
            $portNum = 0
            if (-not [int]::TryParse($inPort, [ref]$portNum) -or $portNum -lt 1 -or $portNum -gt 65535) {
                Show-ErrorBox "SMB Port は 1 ～ 65535 の整数で入力してください。" "入力エラー"
                return
            }
            if ([string]::IsNullOrWhiteSpace($inShare)) {
                Show-ErrorBox "SMB Share を入力してください。" "入力エラー"
                return
            }
            if ([string]::IsNullOrWhiteSpace($inUser)) {
                Show-ErrorBox "SMB Username を入力してください。" "入力エラー"
                return
            }
            if ([string]::IsNullOrWhiteSpace($inMount) -or [string]::IsNullOrWhiteSpace($inTrash)) {
                Show-ErrorBox "Mount Dir および Trash Dir を入力してください。" "入力エラー"
                return
            }
            if ($inMount.Equals($inTrash, [System.StringComparison]::OrdinalIgnoreCase)) {
                Show-ErrorBox "Mount Dir と Trash Dir には別のフォルダを指定してください。" "入力エラー"
                return
            }
            if ([string]::IsNullOrEmpty($inPw)) {
                $ans = [System.Windows.Forms.MessageBox]::Show(
                    "SMB Password が空のままです。このまま続行しますか？",
                    "パスワード確認",
                    [System.Windows.Forms.MessageBoxButtons]::YesNo,
                    [System.Windows.Forms.MessageBoxIcon]::Warning
                )
                if ($ans -ne [System.Windows.Forms.DialogResult]::Yes) {
                    return
                }
            }
        }

        foreach ($reqFile in @("shamd.exe", "shamctl.exe", "uninstall.bat", "uninstall.ps1")) {
            $srcPath = Join-Path $script:ScriptDir $reqFile
            if (-not (Test-Path $srcPath)) {
                Show-ErrorBox "同梱ファイルが見つかりません: $srcPath"
                return
            }
        }

        $script:FinalMountDir = $inMount
        $script:FinalTrashDir = $inTrash
        $script:TxtLog.Clear()
        $script:ProgressBar.Value = 0
        $script:IsInstalling = $true
        $script:InstallSucceeded = $false
        Set-StepUI -Step 2

        try {
            if ($binaryOnly) {
                Append-Log "モード: 既存設定を維持したバイナリのみ上書き更新"
            } else {
                Append-Log "モード: フルセットアップ（設定ファイル生成・環境変数更新あり）"
            }

            # Step 1: 既存プロセス停止 & ファイル配置
            Update-Progress -Percent 10 -Status "[1/5] 既存プロセスの停止とファイル配置..."
            Append-Log "既存 SHAM プロセスの停止を確認しています..."
            $existingCtl = Join-Path $script:InstallDir "shamctl.exe"
            if (Test-Path $existingCtl) {
                $shutRes = Invoke-HiddenProcess -FilePath $existingCtl -Arguments "shutdown" -TimeoutMs 5000
                Append-Log "shamctl shutdown 実行完了 (exit=$($shutRes.ExitCode))"
                Wait-WithEvents -Milliseconds 1000
            }
            $runningDaemons = @(Get-Process -Name "shamd" -ErrorAction SilentlyContinue)
            if ($runningDaemons.Count -gt 0) {
                Append-Log "残存 shamd プロセス ($($runningDaemons.Count) 件) を停止しています..."
                $runningDaemons | Stop-Process -Force -ErrorAction SilentlyContinue
                Wait-WithEvents -Milliseconds 500
            }

            $cacheDir = Join-Path $script:InstallDir "cache"
            $logDir   = if ($binaryOnly) { $script:ExistingLogDir } else { Join-Path $script:InstallDir "logs" }
            if ($binaryOnly) {
                New-Item -ItemType Directory -Force -Path $script:InstallDir | Out-Null
            } else {
                New-Item -ItemType Directory -Force -Path $script:InstallDir, $cacheDir, $logDir, $inMount, $inTrash | Out-Null
            }
            Append-Log "ディレクトリ準備完了: $($script:InstallDir)"

            # 古い .old ファイルが残っていれば掃除
            Get-ChildItem -Path $script:InstallDir -Filter "*.old" -File -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -like "shamd*" -or $_.Name -like "shamctl*" } |
                ForEach-Object { Remove-Item -Path $_.FullName -Force -ErrorAction SilentlyContinue }

            foreach ($f in @("shamd.exe", "shamctl.exe", "uninstall.bat", "uninstall.ps1")) {
                Copy-FileWithOldFallback -SourcePath (Join-Path $script:ScriptDir $f) -DestPath (Join-Path $script:InstallDir $f)
                Append-Log "コピー完了: $f -> $($script:InstallDir)"
            }
            Update-Progress -Percent 25 -Status "[1/5] ファイル配置完了"

            # Step 2: config.smb.toml 生成（上書き更新モードではスキップ）
            if ($binaryOnly) {
                Update-Progress -Percent 45 -Status "[2/5] 既存の config.smb.toml を維持しました"
                Append-Log "既存の設定ファイルをそのまま維持しました: $($script:ConfigPath)"
            } else {
                Update-Progress -Percent 35 -Status "[2/5] config.smb.toml を生成しています..."
                $escHost  = Escape-TomlString $inHost
                $escShare = Escape-TomlString $inShare
                $escUser  = Escape-TomlString $inUser
                $escMount = Escape-TomlString $inMount
                $escTrash = Escape-TomlString $inTrash
                $escCache = Escape-TomlString $cacheDir
                $escDb    = Escape-TomlString (Join-Path $cacheDir "state.db")
                $escLog   = Escape-TomlString $logDir

                $cfg = @"
[remote]
host = "$escHost"
port = $portNum
share = "$escShare"
username = "$escUser"
password_env = "SHAM_SMB_PASSWORD"
sentinel_file = ".vfs_root_marker"
probe_timeout_ms = 2000

[local]
mount_point = "$escMount"
cache_dir = "$escCache"
db_path = "$escDb"
trash_dir = "$escTrash"
trash_retention_days = 30
log_dir = "$escLog"
min_free_gb = 2

[sync]
reconcile_interval_sec = 30
writeback_debounce_ms = 800
quiet_period_sec = 3
delete_breaker_min_count = 10
delete_breaker_ratio = 0.05
orphan_tmp_gc_sec = 3600

[ipc]
socket_path = "\\\\.\\pipe\\sham"
trigger_bind = "127.0.0.1:19876"
"@
                [System.IO.File]::WriteAllText($script:ConfigPath, $cfg, (New-Object System.Text.UTF8Encoding $false))
                Append-Log "設定ファイル生成完了: $($script:ConfigPath)"
                Update-Progress -Percent 45 -Status "[2/5] config.smb.toml 生成完了"
            }

            # Step 3: SHAM_SMB_PASSWORD 永続化（上書き更新モードではスキップ）
            if ($binaryOnly) {
                Update-Progress -Percent 60 -Status "[3/5] 既存の環境変数を維持しました"
                Append-Log "既存のユーザー環境変数 SHAM_SMB_PASSWORD をそのまま維持しました。"
            } else {
                Update-Progress -Percent 55 -Status "[3/5] ユーザー環境変数 SHAM_SMB_PASSWORD を保存しています..."
                [Environment]::SetEnvironmentVariable("SHAM_SMB_PASSWORD", $inPw, "User")
                $env:SHAM_SMB_PASSWORD = $inPw
                Append-Log "ユーザー環境変数 SHAM_SMB_PASSWORD を更新しました。"
                Update-Progress -Percent 60 -Status "[3/5] 環境変数保存完了"
            }

            # Step 4: タスクスケジューラ登録 & PATH 追加
            Update-Progress -Percent 70 -Status "[4/5] タスクスケジューラ登録と PATH 更新を行っています..."
            $shamdExe = Join-Path $script:InstallDir "shamd.exe"
            $action = New-ScheduledTaskAction `
                -Execute $shamdExe `
                -Argument "--config `"$($script:ConfigPath)`"" `
                -WorkingDirectory $script:InstallDir
            $trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
            $settings = New-ScheduledTaskSettingsSet `
                -AllowStartIfOnBatteries `
                -DontStopIfGoingOnBatteries `
                -ExecutionTimeLimit (New-TimeSpan -Seconds 0) `
                -RestartCount 3 `
                -RestartInterval (New-TimeSpan -Minutes 1)
            Register-ScheduledTask `
                -TaskName "SHAM-Daemon" `
                -Action $action `
                -Trigger $trigger `
                -Settings $settings `
                -Force | Out-Null
            Append-Log "タスクスケジューラ 'SHAM-Daemon' を登録しました。"

            $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
            $pathItems = @()
            if (-not [string]::IsNullOrWhiteSpace($userPath)) {
                $pathItems = @($userPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
            }
            $alreadyInPath = $false
            foreach ($p in $pathItems) {
                if ($p.TrimEnd('\').Equals($script:InstallDir.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase)) {
                    $alreadyInPath = $true
                    break
                }
            }
            if (-not $alreadyInPath) {
                $newPath = if ($pathItems.Count -eq 0) { $script:InstallDir } else { ($pathItems + $script:InstallDir) -join ';' }
                [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
                Append-Log "ユーザー PATH に $($script:InstallDir) を追加しました。"
            } else {
                Append-Log "ユーザー PATH に $($script:InstallDir) は既に含まれています。"
            }
            Update-Progress -Percent 80 -Status "[4/5] タスク登録・PATH 更新完了"

            # Step 5: デーモン起動 & shamctl status 疎通確認
            Update-Progress -Percent 88 -Status "[5/5] SHAM デーモンを起動して疎通確認しています..."
            Start-ScheduledTask -TaskName "SHAM-Daemon"
            Append-Log "タスク 'SHAM-Daemon' を起動しました。起動完了を待機しています..."
            Wait-WithEvents -Milliseconds 2000

            $ctlExe = Join-Path $script:InstallDir "shamctl.exe"
            $statusSummary = ""
            for ($attempt = 1; $attempt -le 3; $attempt++) {
                $res = Invoke-HiddenProcess -FilePath $ctlExe -Arguments "status" -TimeoutMs 6000
                if ($res.ExitCode -eq 0) {
                    $statusSummary = $res.StdOut
                    if ([string]::IsNullOrWhiteSpace($statusSummary)) { $statusSummary = "正常稼働中 (exit=0)" }
                    Append-Log "shamctl status 応答 (試行 $attempt):`r`n$statusSummary"
                    break
                } else {
                    $errDetail = if (-not [string]::IsNullOrWhiteSpace($res.StdErr)) { $res.StdErr } else { $res.StdOut }
                    Append-Log "shamctl status 待機中 (試行 $attempt, exit=$($res.ExitCode)): $errDetail"
                    if ($attempt -lt 3) {
                        Wait-WithEvents -Milliseconds 1000
                    } else {
                        $statusSummary = "起動確認待ち (詳細は $logDir をご確認ください)"
                    }
                }
            }

            $doneMsg = if ($binaryOnly) { "バイナリの上書き更新が完了しました。" } else { "インストールが完了しました。" }
            Update-Progress -Percent 100 -Status $doneMsg
            Append-Log "すべての手順が完了しました。"
            Wait-WithEvents -Milliseconds 400

            $modeLabel = if ($binaryOnly) { "バイナリのみ上書き更新（既存設定を維持）" } else { "新規インストール / 再設定" }
            $statusLine = ($statusSummary -split "`r?`n" | Select-Object -First 2) -join " / "
            $script:LblSummary.Text = (
                "実行モード : $modeLabel`r`n" +
                "マウント先 : $inMount`r`n" +
                "削除退避先 : $inTrash`r`n" +
                "ログ出力先 : $logDir`r`n" +
                "設定ファイル : $($script:ConfigPath)`r`n" +
                "稼働状態 : $statusLine"
            )

            $script:InstallSucceeded = $true
            $script:IsInstalling = $false
            Set-StepUI -Step 3
        } catch {
            $script:IsInstalling = $false
            $errMsg = $_.Exception.Message
            Append-Log "[ERROR] $errMsg"
            Update-Progress -Percent $script:ProgressBar.Value -Status "処理中にエラーが発生しました。"
            $script:BtnBack.Visible = $true
            $script:BtnBack.Enabled = $true
            $script:BtnPrimary.Visible = $false
            $script:BtnCancel.Text = "閉じる"
            $script:BtnCancel.Enabled = $true
            Show-ErrorBox "処理中にエラーが発生しました。`r`n`r`n詳細:`r`n$errMsg"
        }
    }

    # --- ボタンイベント ---
    $script:BtnBack.Add_Click({
        try {
            if (-not $script:IsInstalling) {
                Set-StepUI -Step 1
            }
        } catch {
            Show-ErrorBox $_.Exception.Message
        }
    })

    $script:BtnPrimary.Add_Click({
        try {
            if ($script:CurrentStep -eq 1) {
                Run-Installation
            } elseif ($script:CurrentStep -eq 3) {
                if ($script:ChkOpenExplorer.Checked -and (Test-Path $script:FinalMountDir)) {
                    Start-Process -FilePath "explorer.exe" -ArgumentList "`"$($script:FinalMountDir)`""
                }
                $script:Form.Close()
            }
        } catch {
            Show-ErrorBox "処理中に予期しないエラーが発生しました。`r`n`r`n$($_.Exception.Message)"
        }
    })

    $script:BtnCancel.Add_Click({
        if (-not $script:IsInstalling) {
            $script:Form.Close()
        }
    })

    $script:Form.Add_FormClosing({
        param($sender, $e)
        if ($script:IsInstalling) {
            $e.Cancel = $true
        }
    })

    Set-StepUI -Step 1
    [void]$script:Form.ShowDialog()
    $script:Form.Dispose()
} catch {
    Show-ErrorBox "セットアップの起動または実行中にエラーが発生しました。`r`n`r`n$($_.Exception.ToString())"
    exit 1
}
