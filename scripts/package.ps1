param([switch]$Offline)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$target = 'x86_64-pc-windows-msvc'
$cargoFlags = @('--locked')
if ($Offline) { $cargoFlags += '--offline' }
$env:RUST_MIN_STACK = '67108864'

Push-Location -LiteralPath $root
try {
    if ((rustc -vV) -notcontains "host: $target") {
        throw 'Упаковка Windows x64 требует тулчейн x86_64-pc-windows-msvc.'
    }
    cargo build --release @cargoFlags
    if ($LASTEXITCODE -ne 0) { throw 'Сборка Cargo завершилась ошибкой.' }
    $metadata = cargo metadata --format-version 1 --filter-platform $target @cargoFlags
    if ($LASTEXITCODE -ne 0) { throw 'Cargo не вернул список пакетов.' }
    $metadata = $metadata | ConvertFrom-Json
    $graph = cargo tree --target $target -e normal,build --prefix none --format '{p}' @cargoFlags
    if ($LASTEXITCODE -ne 0) { throw 'Cargo не вернул дерево зависимостей.' }
    $used = [Collections.Generic.HashSet[string]]::new()
    foreach ($line in $graph) {
        if ($line -match '^([\w-]+) v([^ ]+)') {
            [void]$used.Add("$($Matches[1])@$($Matches[2])")
        }
    }

    $app = $metadata.packages | Where-Object { $_.id -eq $metadata.resolve.root }
    $dist = (New-Item -ItemType Directory -Path (Join-Path $root 'dist') -Force).FullName
    $stage = (New-Item -ItemType Directory -Path (Join-Path $dist ("package-" + [Guid]::NewGuid().ToString('N')))).FullName
    try {
        $exe = Join-Path $metadata.target_directory 'release/snailx.exe'
        Copy-Item -LiteralPath $exe, 'README.md', 'CHANGELOG.md', 'LICENSE' -Destination $stage
        $licenses = New-Item -ItemType Directory -Path (Join-Path $stage 'licenses')
        $notices = [Collections.Generic.List[string]]::new()
        $notices.Add('Лицензии сторонних компонентов Snail X')
        $notices.Add('Slint используется по Slint Royalty-free License 2.0.')
        $notices.Add('')
        foreach ($package in ($metadata.packages | Sort-Object name, version)) {
            $key = "$($package.name)@$($package.version)"
            if (!$used.Contains($key) -or $package.id -eq $app.id) { continue }

            $notices.Add("$key — $($package.license)")
            $notices.Add("Исходники: https://crates.io/api/v1/crates/$($package.name)/$($package.version)/download")
            $notices.Add('')
            $directory = Split-Path -Parent $package.manifest_path
            $files = @(Get-ChildItem -LiteralPath $directory | Where-Object Name -Match '^(LICENSE|LICENCE|LICENSING|COPYING|COPYRIGHT|NOTICE|AUTHORS)([._-]|S$|$)')
            if ($package.license_file) {
                $files += Get-Item -LiteralPath (Join-Path $directory $package.license_file)
            }
            if ($files.Count) {
                $folder = New-Item -ItemType Directory -Path (Join-Path $licenses.FullName $key)
                $files | Sort-Object FullName -Unique | ForEach-Object {
                    Copy-Item -LiteralPath $_.FullName -Destination $folder.FullName -Recurse
                }
            }
        }
        $notices | Set-Content -LiteralPath (Join-Path $stage 'THIRD-PARTY-NOTICES.txt') -Encoding utf8
        $archive = Join-Path $dist "SnailX-$($app.version)-Windows-x64.zip"
        Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $archive -Force
        $hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $([IO.Path]::GetFileName($archive))" | Set-Content -LiteralPath "$archive.sha256" -Encoding ascii
        Write-Output $archive
    } finally {
        $resolved = (Resolve-Path -LiteralPath $stage).Path
        if ($resolved.StartsWith($dist + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) {
            Remove-Item -LiteralPath $resolved -Recurse -Force
        }
    }
} finally {
    Pop-Location
}
