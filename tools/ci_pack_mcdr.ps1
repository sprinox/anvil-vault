python -m pip install "mcdreforged==2.16.3"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$crate = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value
$manifest = Get-Content mcdr/mcdreforged.plugin.json -Raw | ConvertFrom-Json
if ($manifest.version -ne $crate) { throw "MCDR version $($manifest.version) does not match crate version $crate" }
python -m mcdreforged pack -i mcdr -o dist --ignore-patterns "**/__pycache__/**" "*.pyc"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$package = "dist/AnvilVault-v$crate.mcdr"
if (-not (Test-Path $package)) { throw "Plugin package missing: $package" }
"MCDR_PACKAGE=$package" >> $env:GITHUB_ENV
