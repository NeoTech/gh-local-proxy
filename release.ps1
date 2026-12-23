# Builds the installer, the zip and the Linux tar.gz on this computer, and can publish them.
#
#   .\release.ps1             build into target\dist\out
#   .\release.ps1 -Publish    also create the release on GitHub
#
# Needs Rust with the MSVC toolchain, Inno Setup 6, Git Bash, what linux.sh needs
# and, to publish, gh.
param([switch]$Publish, [switch]$SkipTests)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

function Invoke-Tool([string]$What, [scriptblock]$Do) {
    Write-Host "== $What"
    & $Do
    if ($LASTEXITCODE -ne 0) { throw "$What failed" }
}

# GitHub's ssh does not always answer. Gives up on a dead connection and tries again.
function Invoke-GitHub([scriptblock]$Do) {
    $before = $env:GIT_SSH_COMMAND
    if (-not $before -and -not (git config core.sshCommand)) {
        $env:GIT_SSH_COMMAND = 'ssh -o ConnectTimeout=10 -o ServerAliveInterval=10 -o ServerAliveCountMax=3'
    }
    try {
        foreach ($try in 1..5) {
            $said = & $Do
            if ($LASTEXITCODE -eq 0) { return $said }
            Write-Host "GitHub did not answer (try $try of 5)"
            Start-Sleep -Seconds 3
        }
        throw 'GitHub cannot be reached'
    }
    finally { $env:GIT_SSH_COMMAND = $before }
}

$version = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "([^"]+)"').Groups[1].Value
$tag = "v$version"
$triple = 'x86_64-pc-windows-msvc'
$dist = Join-Path $PSScriptRoot 'target\dist'
$files = Join-Path $dist 'files'
$out = Join-Path $dist 'out'

$iscc = @("${env:ProgramFiles(x86)}\Inno Setup 6", "$env:ProgramFiles\Inno Setup 6", "$env:LOCALAPPDATA\Programs\Inno Setup 6") |
    ForEach-Object { Join-Path $_ 'ISCC.exe' } | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) { throw 'Inno Setup 6 is missing. Install it with: winget install JRSoftware.InnoSetup' }

# The part of the changelog about this version.
$notes = [regex]::Match((Get-Content CHANGELOG.md -Raw), "(?ms)^## $([regex]::Escape($version))\s*\r?\n(.*?)(?=^## |\z)").Groups[1].Value.Trim()
if (-not $notes) { throw "CHANGELOG.md says nothing about $version" }

if ($Publish) {
    # What is published must be what everybody can read.
    if (git status --porcelain) { throw 'There are changes that are not committed' }
    Write-Host '== Look at GitHub'
    Invoke-GitHub { git fetch -q origin main }
    if ((git rev-parse HEAD) -ne (git rev-parse origin/main)) { throw 'main on GitHub is not the same as here. Push first.' }
    if (Invoke-GitHub { git ls-remote --tags origin $tag }) { throw "$tag exists already. Raise the version in Cargo.toml." }
}

if (-not $SkipTests) { Invoke-Tool 'Test' { cargo test -q --workspace } }

# Programs carry the paths they were built in, with the user's name. The C
# runtime goes into the programs, so that they run on any Windows.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$rust = rustc --print sysroot
$flags = @("--remap-path-prefix=$rust=rust", "--remap-path-prefix=$cargoHome=cargo", "--remap-path-prefix=$PSScriptRoot=.", '-Ctarget-feature=+crt-static', '-Clink-arg=/PDBALTPATH:%_PDB%')
# The same for the C libraries among the packages, which use long and short names.
$fso = New-Object -ComObject Scripting.FileSystemObject
$trim = foreach ($d in Get-ChildItem (Join-Path $cargoHome 'registry\src') -Directory) {
    $d.FullName, $fso.GetFolder($d.FullName).ShortPath | ForEach-Object { "/d1trimfile:$_\" }
}
$clBefore = $env:CL
$env:CL = "$($trim | Select-Object -Unique) $clBefore".Trim()
$before = $env:CARGO_ENCODED_RUSTFLAGS
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
try { Invoke-Tool 'Build' { cargo build -q --release --locked --workspace --target $triple --target-dir $dist } }
finally { $env:CARGO_ENCODED_RUSTFLAGS = $before; $env:CL = $clBefore }

foreach ($d in $files, $out) {
    if (Test-Path $d) { Remove-Item -Recurse -Force $d }
    New-Item -ItemType Directory $d | Out-Null
}

# Git's own folder, wherever the git that was found is in it.
$bash = Join-Path (git --exec-path) '..\..\..\bin\bash.exe'
if (-not (Test-Path $bash)) { throw 'Git Bash was not found' }
$targetBefore = $env:CARGO_TARGET_DIR
$env:CARGO_TARGET_DIR = $dist
try { Invoke-Tool 'Build for Linux' { & $bash linux.sh build -q --release --locked -p gh-proxyd -p glp } }
finally { $env:CARGO_TARGET_DIR = $targetBefore }
$linux = Join-Path $dist "linux\gh-local-proxy-$version"
if (Test-Path "$dist\linux") { Remove-Item -Recurse -Force "$dist\linux" }
New-Item -ItemType Directory $linux | Out-Null

$programs = @('gh-local-proxy.exe', 'gh-proxyd.exe', 'glp.exe' | ForEach-Object { , @("$triple\release\$_", $files) }) +
    @('gh-proxyd', 'glp' | ForEach-Object { , @("x86_64-unknown-linux-gnu\release\$_", $linux) })
foreach ($program in $programs) {
    $exe, $to = $program
    $from = Join-Path $dist $exe
    $raw = [IO.File]::ReadAllBytes($from)
    foreach ($text in [Text.Encoding]::GetEncoding(28591).GetString($raw), [Text.Encoding]::Unicode.GetString($raw)) {
        foreach ($private in $env:USERPROFILE, $env:USERPROFILE.Replace('\', '/')) {
            if ($text.IndexOf($private, [StringComparison]::OrdinalIgnoreCase) -ge 0) { throw "$exe contains $private" }
        }
    }
    Copy-Item $from $to
}

Write-Host '== Licenses'
Copy-Item LICENSE (Join-Path $files 'LICENSE.txt')
$used = cargo tree --locked --workspace --target $triple -e normal --prefix none -f '{p}|{l}|{r}' | Sort-Object -Unique
if ($LASTEXITCODE -ne 0) { throw 'cargo tree failed' }
$text = New-Object Text.StringBuilder
[void]$text.AppendLine("GH Local Proxy contains the following software.`r`n")
$seen = @{}
foreach ($line in $used | Where-Object { $_ }) {
    $what, $license, $where = $line -split '\|'
    $name, $number = ($what -split ' ')[0..1]
    $id = "$name-$($number.TrimStart('v'))"
    $folder = Get-Item (Join-Path $cargoHome "registry\src\*\$id") -ErrorAction SilentlyContinue | Select-Object -First 1
    # Our own have no such folder.
    if (-not $folder -or $seen[$id]) { continue }
    $seen[$id] = $true
    [void]$text.AppendLine(('=' * 72))
    [void]$text.AppendLine("$id  License: $license  $where`r`n")
    Get-ChildItem $folder.FullName -Recurse -Depth 2 -File | Where-Object { $_.Name -match '(LICEN[CS]E|COPYING|NOTICE|OFL|UFL|COPYRIGHT)' -and $_.Extension -in '', '.txt', '.md', '.html' -or $_.Name -match '^LICEN[CS]E-' } |
        ForEach-Object { [void]$text.AppendLine([IO.File]::ReadAllText($_.FullName)) }
}
if ($seen.Count -lt 50) { throw 'The licenses of the packages were not found' }
[IO.File]::WriteAllText((Join-Path $files 'THIRD-PARTY-LICENSES.txt'), $text.ToString())

$zip = Join-Path $out "gh-local-proxy-$version-windows-x64.zip"
Compress-Archive -Path "$files\*" -DestinationPath $zip
Copy-Item (Join-Path $files '*.txt') $linux
$tar = Join-Path $out "gh-local-proxy-$version-linux-x64.tar.gz"
# Windows has no mark for programs, so tar is told.
Invoke-Tool 'Linux package' { & $bash -c 'cd "$1" && tar --owner=0 --group=0 --mode=755 -czf "$2" "$3"' x "$dist\linux".Replace('\', '/') (& $bash -c 'cygpath -u "$1"' x $tar) "gh-local-proxy-$version" }
Invoke-Tool 'Installer' { & $iscc /Qp "/DVersion=$version" "/DSource=$files" "/DOutput=$out" installer\gh-local-proxy.iss }

$sums = Get-ChildItem $out -File | ForEach-Object { "$((Get-FileHash $_.FullName).Hash.ToLower())  $($_.Name)" }
[IO.File]::WriteAllText((Join-Path $out 'SHA256SUMS.txt'), ($sums -join "`n") + "`n")
Get-ChildItem $out | Format-Table Name, Length

if ($Publish) {
    $notesFile = Join-Path $dist 'notes.md'
    [IO.File]::WriteAllText($notesFile, $notes)
    $assets = (Get-ChildItem $out -File).FullName
    Invoke-Tool "Publish $tag" { gh release create $tag $assets --repo NeoTech/gh-local-proxy --target (git rev-parse HEAD) --title "GH Local Proxy $version" --notes-file $notesFile }
}
