param(
    [string]$Winmd,
    [switch]$Download,
    [switch]$Check,
    [string]$LayoutProbe,
    [ValidateSet('x86', 'amd64')]
    [string]$Arch = 'x86',
    [string]$OutputDir
)
$ErrorActionPreference = 'Stop'
$repoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$version = '71.0.26-preview'
$packageHash = '758EFE32666596B8596C58A8C46631DA23757A914713B4E88403BBFA5110CB38'
$winmdHash = '0C0E5F11543FD654F9FAD44C1952494BF407D6B067D93C2E5EEF4FCF5D42EDDE'
$cache = Join-Path $repoRoot 'target/tmp/abi-metadata'
if ($Download) {
    New-Item -ItemType Directory -Force $cache | Out-Null
    $archive = Join-Path $cache 'metadata.zip'
    if (!(Test-Path -LiteralPath $archive)) {
        Invoke-WebRequest "https://api.nuget.org/v3-flatcontainer/microsoft.windows.sdk.win32metadata/$version/microsoft.windows.sdk.win32metadata.$version.nupkg" -OutFile $archive
    }
    if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $packageHash) { throw 'Win32Metadata package hash mismatch' }
    $package = Join-Path $cache 'package'
    Expand-Archive -LiteralPath $archive -DestinationPath $package -Force
    $Winmd = Join-Path $package 'Windows.Win32.winmd'
}
if (!$Winmd) { throw 'Pass -Winmd <Windows.Win32.winmd> or -Download' }
if ((Get-FileHash -LiteralPath $Winmd -Algorithm SHA256).Hash -ne $winmdHash) { throw 'Windows.Win32.winmd hash mismatch' }
Add-Type -Path (Join-Path $PSScriptRoot 'Metadata.cs')
function Resolve-CanonicalPath([string]$Path, [int]$SymlinkHops = 0) {
    if ($SymlinkHops -gt 32) { throw "Too many symlink hops while resolving path: $Path" }
    $full = [IO.Path]::GetFullPath($Path)
    $root = [IO.Path]::GetPathRoot($full)
    $trimmed = $full.TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
    $trimmedRoot = if ($root) { $root.TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar) } else { '' }
    if (!$trimmed -or $trimmed -eq $trimmedRoot) {
        return $full
    }
    $parent = Split-Path -Parent $trimmed
    $leaf = Split-Path -Leaf $trimmed
    $resolvedParent = if ($parent -and $parent -ne $trimmed) {
        Resolve-CanonicalPath $parent $SymlinkHops
    } else {
        $parent
    }
    $current = if ($resolvedParent) { Join-Path $resolvedParent $leaf } else { $trimmed }
    $item = Get-Item -LiteralPath $current -Force -ErrorAction SilentlyContinue
    if ($item) {
        $resolvedTarget = $null
        if ($item.PSObject.Methods['ResolveLinkTarget']) {
            $resolvedTarget = $item.ResolveLinkTarget($true)
        }
        if ($resolvedTarget) {
            return (Resolve-CanonicalPath $resolvedTarget.FullName ($SymlinkHops + 1))
        }
        if ($item.LinkTarget) {
            $target = if ([IO.Path]::IsPathRooted($item.LinkTarget)) {
                $item.LinkTarget
            } else {
                Join-Path $resolvedParent $item.LinkTarget
            }
            return (Resolve-CanonicalPath $target ($SymlinkHops + 1))
        }
    }
    return $current.TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
}

function Test-SameOrUnderDir([string]$Candidate, [string]$ProtectedDir) {
    $c = Resolve-CanonicalPath $Candidate
    $d = Resolve-CanonicalPath $ProtectedDir
    $cmp = [StringComparison]::OrdinalIgnoreCase
    return $c.Equals($d, $cmp) -or $c.StartsWith($d + [IO.Path]::DirectorySeparatorChar, $cmp)
}

function Assert-ProbeOutsideReference([string]$ProbePath, [string]$ReferenceDir, [string[]]$Files) {
    if (!$ProbePath) { return }
    if (Test-SameOrUnderDir $ProbePath $ReferenceDir) {
        throw "Refusing to write -LayoutProbe into check reference directory $ReferenceDir."
    }
    $resolvedProbe = Resolve-CanonicalPath $ProbePath
    $cmp = [StringComparison]::OrdinalIgnoreCase
    foreach ($name in $Files) {
        $refFile = Join-Path $ReferenceDir $name
        $refItem = Get-Item -LiteralPath $refFile -Force -ErrorAction SilentlyContinue
        if ($refItem) {
            $resolvedRef = Resolve-CanonicalPath $refFile
            if ($resolvedProbe.Equals($resolvedRef, $cmp)) {
                throw "Refusing to write -LayoutProbe over symlinked check reference file $refFile ($resolvedRef)."
            }
        }
    }
}

$x86Output = Resolve-CanonicalPath (Join-Path $repoRoot 'data/abi')
$generatedFiles = @('signatures.tsv', 'structs.rs', 'com.tsv', 'constants.tsv', 'gfx-iids.rs')
$probePath = if ($LayoutProbe) { Resolve-CanonicalPath $LayoutProbe } else { $null }
if ($probePath -and (Test-SameOrUnderDir $probePath $x86Output)) {
    throw "Refusing to write -LayoutProbe into pinned x86 directory $x86Output."
}
if ($Arch -eq 'x86') {
    $reference = if ($OutputDir) { Resolve-CanonicalPath $OutputDir } else { $x86Output }
    if ($Check) {
        Assert-ProbeOutsideReference $probePath $reference $generatedFiles
        $destination = Join-Path ([IO.Path]::GetTempPath()) ("hitode-abi-check-$Arch-" + [Guid]::NewGuid().ToString('N'))
        try {
            [AbiMetadata]::Generate($Winmd, $destination, (Join-Path $repoRoot 'data/abi/modules.txt'), (Join-Path $repoRoot 'data/abi/crt-input.tsv'), (Join-Path $repoRoot 'data/abi/selected-exports.tsv'), (Join-Path $repoRoot 'data/abi/sdk-input.tsv'), $probePath, $Arch)
            foreach ($name in $generatedFiles) {
                $expected = [IO.File]::ReadAllBytes((Join-Path $reference $name))
                $actual = [IO.File]::ReadAllBytes((Join-Path $destination $name))
                if (![Linq.Enumerable]::SequenceEqual[byte]($expected, $actual)) { throw "Generated file differs: $name" }
            }
            Write-Output 'ABI generated data matches pinned WinMD.'
        } finally {
            Remove-Item -LiteralPath $destination -Recurse -Force -ErrorAction SilentlyContinue
        }
    } else {
        [AbiMetadata]::Generate($Winmd, $reference, (Join-Path $repoRoot 'data/abi/modules.txt'), (Join-Path $repoRoot 'data/abi/crt-input.tsv'), (Join-Path $repoRoot 'data/abi/selected-exports.tsv'), (Join-Path $repoRoot 'data/abi/sdk-input.tsv'), $probePath, $Arch)
    }
} else {
    if ($Check) {
        if (!$OutputDir) {
            throw "-Check with -Arch $Arch requires -OutputDir pointing to a reference $Arch directory (data/abi only tracks x86)."
        }
        $reference = Resolve-CanonicalPath $OutputDir
        if (Test-SameOrUnderDir $reference $x86Output) {
            throw "Refusing to compare -Arch $Arch output against x86 directory $x86Output."
        }
        Assert-ProbeOutsideReference $probePath $reference $generatedFiles
        $destination = Join-Path ([IO.Path]::GetTempPath()) ("hitode-abi-check-$Arch-" + [Guid]::NewGuid().ToString('N'))
        try {
            [AbiMetadata]::Generate($Winmd, $destination, (Join-Path $repoRoot 'data/abi/modules.txt'), $null, $null, $null, $probePath, $Arch)
            foreach ($name in $generatedFiles) {
                $expected = [IO.File]::ReadAllBytes((Join-Path $reference $name))
                $actual = [IO.File]::ReadAllBytes((Join-Path $destination $name))
                if (![Linq.Enumerable]::SequenceEqual[byte]($expected, $actual)) { throw "Generated $Arch file differs: $name" }
            }
            Write-Output "ABI generated $Arch data matches reference directory."
        } finally {
            Remove-Item -LiteralPath $destination -Recurse -Force -ErrorAction SilentlyContinue
        }
    } else {
        $destination = if ($OutputDir) { Resolve-CanonicalPath $OutputDir } else { Resolve-CanonicalPath (Join-Path $cache $Arch) }
        if (Test-SameOrUnderDir $destination $x86Output) {
            throw "Refusing to write -Arch $Arch output into x86 directory $x86Output."
        }
        foreach ($name in $generatedFiles) {
            if (Test-SameOrUnderDir (Join-Path $destination $name) $x86Output) {
                throw "Refusing to write -Arch $Arch file $name into pinned x86 directory $x86Output."
            }
        }
        [AbiMetadata]::Generate($Winmd, $destination, (Join-Path $repoRoot 'data/abi/modules.txt'), $null, $null, $null, $probePath, $Arch)
    }
}
