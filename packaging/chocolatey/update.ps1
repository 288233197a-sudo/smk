$ErrorActionPreference = 'Stop'

$repository = '288233197a-sudo/smk'
$releaseApi = "https://api.github.com/repos/$repository/releases/latest"
$assetName = 'smk-windows-x86_64.exe'

function global:au_GetLatest {
    $headers = @{
        Accept = 'application/vnd.github+json'
        'X-GitHub-Api-Version' = '2022-11-28'
        'User-Agent' = 'SMK-Chocolatey-AU'
    }

    $release = Invoke-RestMethod -Uri $releaseApi -Headers $headers -Method Get

    if ($release.draft -or $release.prerelease) {
        throw 'GitHub returned a draft or prerelease; refusing to publish it to Chocolatey.'
    }

    if ($release.tag_name -notmatch '^v?(?<version>\d+\.\d+\.\d+(?:\.\d+)?)$') {
        throw "Unexpected SMK release tag: $($release.tag_name)"
    }

    $asset = @($release.assets | Where-Object { $_.name -eq $assetName } | Select-Object -First 1)
    if ($asset.Count -ne 1 -or [string]::IsNullOrWhiteSpace($asset[0].browser_download_url)) {
        throw "Release $($release.tag_name) does not contain the expected asset: $assetName"
    }

    return @{
        Version    = $Matches.version
        URL64      = $asset[0].browser_download_url
        ReleaseUrl = $release.html_url
    }
}

function global:au_SearchReplace {
    @{
        'tools\chocolateyInstall.ps1' = @{
            "(?m)(^\s*[$]url64\s*=\s*)('[^']*')" = ('$1' + "'" + $Latest.URL64 + "'")
            "(?m)(^\s*[$]checksum64\s*=\s*)('[^']*')" = ('$1' + "'" + $Latest.Checksum64 + "'")
        }
        'smk.nuspec' = @{
            "(?m)(<releaseNotes>)[^<]*(</releaseNotes>)" = ('$1' + $Latest.ReleaseUrl + '$2')
        }
    }
}

update
