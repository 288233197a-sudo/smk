$ErrorActionPreference = 'Stop'

$packageName = 'smk'
$toolsDir = Split-Path -Parent $MyInvocation.MyCommand.Definition
$fileFullPath = Join-Path $toolsDir 'smk.exe'

$url64 = 'https://github.com/288233197a-sudo/smk/releases/download/v26.4.16/smk-windows-x86_64.exe'
$checksum64 = '0b14ee9c13aefb538fa59caf474c7aabc274c8c20928eee5dcc8af93efea0627'

$downloadArgs = @{
  PackageName    = $packageName
  FileFullPath   = $fileFullPath
  Url64bit       = $url64
  Checksum64     = $checksum64
  ChecksumType64 = 'sha256'
}

Get-ChocolateyWebFile @downloadArgs
