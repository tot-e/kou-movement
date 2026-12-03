param([switch]$Uninstall, [string]$Exe)
$ErrorActionPreference = 'Stop'
if (!$Exe) {
    $Exe = Join-Path $PSScriptRoot 'kou-movement.exe'
    if (!(Test-Path -LiteralPath $Exe -PathType Leaf)) {
        $Exe = Join-Path $PSScriptRoot 'target\release\kou-movement.exe'
    }
}
$Exe = [IO.Path]::GetFullPath($Exe)
if (!$Uninstall) { $Exe = (Resolve-Path -LiteralPath $Exe).ProviderPath }
$quoted = '"{0}"' -f $Exe
$registry = [Microsoft.Win32.Registry]::CurrentUser
$classes = [ordered]@{
    copy='{23F73C8F-80DA-4766-AA4F-D55D8FC52946}'
    move='{1EF07291-D264-4C43-A8EE-0939CE14A772}'
}
function Test-RegistryValue($Path, $Name, $Expected) {
    $key = $registry.OpenSubKey($Path)
    if (!$key) { return $false }
    try { return $key.GetValue($Name) -eq $Expected }
    finally { $key.Dispose() }
}
foreach ($operation in $classes.Keys) {
    $id = $classes[$operation]
    $classKey = "Software\Classes\CLSID\$id"
    $serverCommand = "$quoted --explorer-$operation"
    $path = "Software\Classes\AllFilesystemObjects\shell\kou-movement-$operation"
    if ($Uninstall) {
        if (Test-RegistryValue "$path\DropTarget" 'CLSID' $id) {
            $registry.DeleteSubKeyTree($path, $false)
        }
        if (Test-RegistryValue "$classKey\LocalServer32" '' $serverCommand) {
            $registry.DeleteSubKeyTree($classKey, $false)
        }
    } else {
        $server = $registry.CreateSubKey("$classKey\LocalServer32")
        try {
            $server.SetValue('', $serverCommand)
            $server.SetValue('ServerExecutable', $Exe)
        } finally { $server.Dispose() }
        $verb = $registry.CreateSubKey($path)
        try {
            $verb.SetValue('', $(if ($operation -eq 'copy') { 'Copy with kou movement' } else { 'Move with kou movement' }))
            $verb.SetValue('MultiSelectModel', 'Player')
            $verb.SetValue('NeverDefault', '')
            $verb.SetValue('Icon', "$quoted,0")
            $drop = $verb.CreateSubKey('DropTarget')
            try { $drop.SetValue('CLSID', $id) }
            finally { $drop.Dispose() }
        } finally { $verb.Dispose() }
    }
    foreach ($type in '*','Directory') {
        $legacy = "Software\Classes\$type\shell\kou-movement-$operation"
        if (Test-RegistryValue "$legacy\command" '' ('{0} {1} "%1"' -f $quoted, $operation)) {
            $registry.DeleteSubKeyTree($legacy, $false)
        }
    }
}

