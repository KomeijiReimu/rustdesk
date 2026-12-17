param([long]$Handle, [int]$Owner)
# Exit 0 = UIA invocation, 10 = local OCR click. Neither is proof of a retry.
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:GITHUB_REPOSITORY -cne 'KomeijiReimu/rustdesk' -or
    $env:GH_TOKEN -or $env:GITHUB_TOKEN -or !$Handle -or !$Owner) { exit 20 }
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class DesktopProbe {
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out int pid);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, [Out] int[] rect);
    [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(long xy);
    [DllImport("user32.dll")] public static extern IntPtr GetAncestor(IntPtr h, int kind);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint x, uint y, uint d, UIntPtr e);
}
'@
[void][DesktopProbe]::SetProcessDPIAware()
$hwnd = [IntPtr]$Handle
$process = 0
[void][DesktopProbe]::GetWindowThreadProcessId($hwnd, [ref]$process)
if ($process -ne $Owner -or (Get-Process -Id $Owner).Path -ine (Join-Path $env:RUNNER_TEMP 'lan-builds\candidate\rustdesk.exe')) { exit 21 }
$label = 'Use server relay once'
$invoke = $null
try {
    Add-Type -AssemblyName @('UIAutomationClient', 'UIAutomationTypes')
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)
    $condition = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::NameProperty, $label)
    foreach ($attempt in 1..3) {
        $buttons = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $condition)
        if ($buttons.Count -gt 1) { break }
        if ($buttons.Count -eq 1 -and $buttons[0].Current.IsEnabled -and !$buttons[0].Current.IsOffscreen) {
            $invoke = $buttons[0].GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)
            break
        }
        Start-Sleep -Milliseconds 250
    }
} catch {
    # A custom Flutter renderer may not expose a semantics tree or InvokePattern.
    $invoke = $null
}
if ($null -ne $invoke) {
    $invoke.Invoke()
    exit 0
}

# Windows PowerShell 5.1 WinRT projection, entirely local and in-memory.
Add-Type -AssemblyName @('System.Runtime.WindowsRuntime', 'System.Drawing')
$engine = [Type]::GetType('Windows.Media.Ocr.OcrEngine, Windows.Foundation, ContentType=WindowsRuntime', $true)
$ocrResult = [Type]::GetType('Windows.Media.Ocr.OcrResult, Windows.Foundation, ContentType=WindowsRuntime', $true)
$bitmapDecoder = [Type]::GetType('Windows.Graphics.Imaging.BitmapDecoder, Windows.Graphics.Imaging, ContentType=WindowsRuntime', $true)
$softwareBitmap = [Type]::GetType('Windows.Graphics.Imaging.SoftwareBitmap, Windows.Graphics.Imaging, ContentType=WindowsRuntime', $true)
$task = [System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
    $_.Name -eq 'AsTask' -and $_.IsGenericMethod -and $_.GetParameters().Count -eq 1 -and
    $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
} | Select-Object -First 1
function Await-Result($Operation, [Type]$ResultType) {
    $pending = $task.MakeGenericMethod($ResultType).Invoke($null, @($Operation))
    if (!$pending.Wait(4000)) { exit 23 }
    return $pending.Result
}
$ocr = $engine::TryCreateFromUserProfileLanguages()
if (!$ocr) { exit 24 }
[void][DesktopProbe]::SetForegroundWindow($hwnd)
Start-Sleep -Milliseconds 400
$rect = [int[]]::new(4)
if ([DesktopProbe]::GetForegroundWindow() -ne $hwnd -or ![DesktopProbe]::GetWindowRect($hwnd, $rect)) { exit 25 }
$w = $rect[2] - $rect[0]
$h = $rect[3] - $rect[1]
$shot = [System.Drawing.Bitmap]::new($w, $h)
$graphics = [System.Drawing.Graphics]::FromImage($shot)
$graphics.CopyFromScreen($rect[0], $rect[1], 0, 0, $shot.Size)
$graphics.Dispose()
$scale = if (2 * [Math]::Max($w, $h) -le $engine::MaxImageDimension) { 2 } else { 1 }
$zoom = [System.Drawing.Bitmap]::new($shot, ($w * $scale), ($h * $scale))
$shot.Dispose()
$memory = [System.IO.MemoryStream]::new()
$zoom.Save($memory, [System.Drawing.Imaging.ImageFormat]::Png)
$zoom.Dispose()
$memory.Position = 0
$stream = [System.IO.WindowsRuntimeStreamExtensions]::AsRandomAccessStream($memory)
$decoder = Await-Result ($bitmapDecoder::CreateAsync($stream)) $bitmapDecoder
$bitmap = Await-Result ($decoder.GetSoftwareBitmapAsync()) $softwareBitmap
$result = Await-Result ($ocr.RecognizeAsync($bitmap)) $ocrResult
$hits = @()
foreach ($line in $result.Lines) {
    $words = @($line.Words)
    for ($i = 0; $i + 3 -lt $words.Count; $i++) {
        if (($words[$i..($i + 3)].Text -join ' ') -ieq $label) { $hits += $words[$i + 1].BoundingRect }
    }
}
if ($hits.Count -ne 1) { exit 26 }
$x = [int]($rect[0] + ($hits[0].X + $hits[0].Width / 2) / $scale)
$y = [int]($rect[1] + ($hits[0].Y + $hits[0].Height / 2) / $scale)
$point = ([long]$y -shl 32) -bor ([long]$x -band 4294967295)
$target = [DesktopProbe]::GetAncestor([DesktopProbe]::WindowFromPoint($point), 2)
if ($target -ne $hwnd -or [DesktopProbe]::GetForegroundWindow() -ne $hwnd -or ![DesktopProbe]::SetCursorPos($x, $y)) { exit 27 }
[DesktopProbe]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
[DesktopProbe]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
exit 10
