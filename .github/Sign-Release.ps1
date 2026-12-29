#requires -Version 7.2
# Default mode verifies an existing sidecar. Signing is an explicit, local maintainer step.
using namespace System.Security.Cryptography
[CmdletBinding(DefaultParameterSetName = 'Verify')]
param(
    [Parameter(Mandatory)][string] $File,
    [Parameter(Mandatory)][ValidatePattern('^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$')][string] $Version,
    [Parameter(Mandatory, ParameterSetName='Sign')][string] $KeyName,
    [Parameter(Mandatory, ParameterSetName='Sign')][ValidatePattern('^[0-9a-fA-F]{64}$')][string] $ExpectedSha256
)
$ErrorActionPreference = 'Stop'
$asset = Get-Item -LiteralPath $File
if ($asset.Name -cnotin 'smooth.exe','smooth-arm64.exe' -or $asset.Length -lt 1 -or $asset.Length -gt 64MB) {
    throw 'Unexpected release file name or size.'
}
$public = [Convert]::FromHexString([IO.File]::ReadAllText((Join-Path $PSScriptRoot 'update-key.hex')).Trim())
if ($public.Length -ne 72 -or [BitConverter]::ToString($public,0,8) -ne '45-43-53-31-20-00-00-00') {
    throw 'Invalid Smooth signing public key.'
}
$detached = $asset.FullName + '.sig'
$stream = [IO.File]::Open($asset.FullName, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
try {
    $sha = [Convert]::ToHexString([SHA256]::HashData($stream)).ToLowerInvariant()
    $lines = @('Smooth update v1', 'Kanggod9/smooth', $asset.Name, $Version, $stream.Length.ToString([Globalization.CultureInfo]::InvariantCulture), $sha, '')
    $message = [Text.Encoding]::UTF8.GetBytes([string]::Join([char]10, [string[]]$lines))
    if ($PSCmdlet.ParameterSetName -eq 'Sign') {
        if ($sha -ne $ExpectedSha256) { throw 'The file differs from the approved build.' }
        if ($asset.VersionInfo.ProductName -cne 'Smooth' -or $asset.VersionInfo.ProductVersion -cne $Version) {
            throw 'The executable version does not match the release.'
        }
        $reader = [IO.BinaryReader]::new($stream, [Text.Encoding]::ASCII, $true)
        try {
            $stream.Position = 0x3c
            $stream.Position = $reader.ReadUInt32()
            $machine = if ($asset.Name -ceq 'smooth.exe') { 0x8664 } else { 0xaa64 }
            if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne $machine) {
                throw 'The executable targets a different processor.'
            }
        } finally { $reader.Dispose() }
        $key = [CngKey]::Open($KeyName, [CngProvider]::MicrosoftSoftwareKeyStorageProvider)
        try {
            $pinned = [Convert]::ToHexString($public)
            if ([Convert]::ToHexString($key.Export([CngKeyBlobFormat]::EccPublicBlob)) -cne $pinned) {
                throw 'The selected key does not match the pinned public key.'
            }
            $signer = [ECDsaCng]::new($key)
            try {
                $sig = $signer.SignData($message, [HashAlgorithmName]::SHA256, [DSASignatureFormat]::IeeeP1363FixedFieldConcatenation)
            } finally { $signer.Dispose() }
        } finally { $key.Dispose() }
    } else {
        if ((Get-Item -LiteralPath $detached).Length -ne 64) { throw 'Unexpected signature size.' }
        $sig = [IO.File]::ReadAllBytes($detached)
    }
    $publicKey = [CngKey]::Import($public, [CngKeyBlobFormat]::EccPublicBlob)
    try {
        $verifier = [ECDsaCng]::new($publicKey)
        try {
            if ($sig.Length -ne 64 -or !$verifier.VerifyData($message, $sig, [HashAlgorithmName]::SHA256, [DSASignatureFormat]::IeeeP1363FixedFieldConcatenation)) {
                throw 'Release verification failed.'
            }
        } finally { $verifier.Dispose() }
    } finally { $publicKey.Dispose() }
    if ($PSCmdlet.ParameterSetName -eq 'Sign') {
        $out = [IO.File]::Open($detached, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        try { $out.Write($sig, 0, $sig.Length) } finally { $out.Dispose() }
    }
    Write-Output "Verified Smooth $Version $($asset.Name) $sha"
} finally { $stream.Dispose() }
