#Requires -Version 7.0
# Run from any directory with a native x64 MSVC Rust toolchain (CI uses 1.101.0).
# -SkipBuild packages an existing pair of binaries from Cargo's release directory.
[CmdletBinding()]
param([switch] $SkipBuild)

$ErrorActionPreference = 'Stop'

function Assert-WindowsExecutable([string] $Path, [string] $Subsystem) {
    $reader = [System.Reflection.PortableExecutable.PEReader]::new([IO.File]::OpenRead($Path))
    try {
        $headers = $reader.PEHeaders
        if ($headers.CoffHeader.Machine -ne 'Amd64' -or $headers.PEHeader.Subsystem -ne $Subsystem) {
            throw "Expected an x64 $Subsystem binary at $Path"
        }
    } finally {
        $reader.Dispose()
    }
}

# Match the bundled DuckDB version in Cargo.lock. Never ship an unchecked
# native extension, even if it was already present in the local DuckDB cache.
function Get-SqliteScanner([string] $ReleaseDir) {
    $version = 'v2.0.1'
    $hash = '2E2ADAB4FFF7FCEE930E072D3CDABFD780997A9D8703DB8CF32AC16F8D6C1D5F'
    $name = 'sqlite_scanner.duckdb_extension'
    $target = Join-Path $ReleaseDir $name
    $cached = Join-Path $env:USERPROFILE ".duckdb\extensions\$version\windows_amd64\$name"
    foreach ($file in @($target, $cached)) {
        if ((Test-Path -LiteralPath $file -PathType Leaf) -and (Get-FileHash -LiteralPath $file).Hash -eq $hash) {
            if ($file -ne $target) { Copy-Item -LiteralPath $file -Destination $target }
            return $target
        }
    }

    $temp = Join-Path $ReleaseDir ([IO.Path]::GetRandomFileName())
    try {
        $url = "https://extensions.duckdb.org/$version/windows_amd64/$name.gz"
        $response = Invoke-WebRequest -Uri $url -TimeoutSec 180
        $gzip = [IO.Compression.GZipStream]::new($response.RawContentStream, [IO.Compression.CompressionMode]::Decompress)
        try {
            $outFile = [IO.File]::Create($temp)
            try { $gzip.CopyTo($outFile) } finally { $outFile.Dispose() }
        } finally { $gzip.Dispose() }
        if ((Get-FileHash -LiteralPath $temp).Hash -ne $hash) { throw 'Unexpected DuckDB SQLite extension checksum.' }
        [IO.File]::Move($temp, $target, $true)
        return $target
    } finally {
        if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp }
    }
}

Push-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
try {
    $compiler = rustc -vV
    if (-not $IsWindows -or $LASTEXITCODE -ne 0 -or $compiler -notcontains 'host: x86_64-pc-windows-msvc') {
        throw 'Use the native x86_64-pc-windows-msvc toolchain on Windows.'
    }
    if ($env:CARGO_BUILD_TARGET) {
        throw 'Unset CARGO_BUILD_TARGET to build into the native release directory.'
    }

    $metadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'Could not read Cargo metadata.' }
    $version = ($metadata.packages | Where-Object name -eq 'duckanything').version
    $release = Join-Path $metadata.target_directory 'release'
    $cli = Join-Path $release 'duckanything.exe'
    $gui = Join-Path $release 'duckanything-gui.exe'

    if (-not $SkipBuild) {
        # Check what Cargo actually built, even if a user-level config sets build.target.
        $built = cargo build --locked --release --bins -p duckanything -p duckanything-gui --message-format=json-render-diagnostics |
            ConvertFrom-Json | Where-Object executable | Select-Object -ExpandProperty executable
        if ($LASTEXITCODE -ne 0) { throw 'Windows release build failed.' }
        if ($built -notcontains $cli -or $built -notcontains $gui) {
            throw "Unexpected Cargo build target. Check build.target in Cargo config. Expected $release"
        }
    }

    Assert-WindowsExecutable $cli 'WindowsCui'
    Assert-WindowsExecutable $gui 'WindowsGui'
    $reported = & $cli --version
    if ($LASTEXITCODE -ne 0 -or $reported -ne "duckanything $version") {
        throw "Expected duckanything $version. Rebuild both Windows executables."
    }

    # Only include these files. The GUI launches the stdio MCP server from its own directory.
    $entries = [ordered]@{
        'sqlite_scanner.duckdb_extension' = Get-SqliteScanner $release
        'LICENSE-duckdb-sqlite.txt' = Join-Path $metadata.workspace_root 'docs/LICENSE-duckdb-sqlite.txt'
        'duckanything-gui.exe' = $gui
        'duckanything.exe'     = $cli
        'LICENSE'              = Join-Path $metadata.workspace_root 'LICENSE'
        '使用说明.md'          = Join-Path $metadata.workspace_root 'docs/Windows.zh-CN.md'
    }
    $zip = Join-Path $release "DuckAnything-$version-windows-x64.zip"
    $temporary = Join-Path $release ([IO.Path]::GetRandomFileName())
    try {
        $archive = [IO.Compression.ZipFile]::Open($temporary, 'Create', [Text.Encoding]::UTF8)
        try {
            foreach ($entry in $entries.GetEnumerator()) {
                [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $entry.Value, $entry.Key)
            }
        } finally {
            $archive.Dispose()
        }
        [IO.File]::Move($temporary, $zip, $true)
    } finally {
        if (Test-Path -LiteralPath $temporary) { Remove-Item -LiteralPath $temporary }
    }
    Write-Output $zip
} finally {
    Pop-Location
}
