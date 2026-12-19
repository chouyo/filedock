# Build FileDock with the fixed WebView2 runtime. See build-windows.ps1.
#
# Usage:
#   .\scripts\build-fixed.ps1 -RuntimePath <directory-or-cab>

param([string]$RuntimePath)

& "$PSScriptRoot/build-windows.ps1" -Type fixed -RuntimePath $RuntimePath
exit $LASTEXITCODE
