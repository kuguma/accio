param(
    [string]$Tag,
    [string]$OutputPath
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$encoding = [Console]::OutputEncoding
try {
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
    $metadataText = & cargo metadata --manifest-path (Join-Path $root 'Cargo.toml') --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw 'Cargo metadata failed' }
} finally {
    [Console]::OutputEncoding = $encoding
}
$metadata = $metadataText | ConvertFrom-Json
$package = @($metadata.packages | Where-Object { $_.name -ceq 'accio' })
if ($package.Count -ne 1) { throw 'Expected one accio package' }
$version = [string]$package[0].version
if (-not $Tag) { $Tag = "v$version" }
if ($Tag -notmatch '^v[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z][0-9A-Za-z.-]*)?(?:\+[0-9A-Za-z][0-9A-Za-z.-]*)?$') { throw 'Invalid release tag' }
if ($Tag -cne "v$version") { throw "Tag $Tag does not match Cargo version $version" }
$notes = Join-Path $root "docs/releases/$Tag.md"
if (-not (Test-Path -LiteralPath $notes -PathType Leaf)) { throw "Missing release notes: docs/releases/$Tag.md" }
if ([string]::IsNullOrWhiteSpace([IO.File]::ReadAllText($notes))) { throw 'Release notes are empty' }
if ($OutputPath) { Copy-Item -LiteralPath $notes -Destination $OutputPath }
[pscustomobject]@{
    Tag = $Tag
    Version = $version
    Prerelease = $version -match '^[0-9]+\.[0-9]+\.[0-9]+-'
    Notes = $notes
}
