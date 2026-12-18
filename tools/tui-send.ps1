# Drive the running mcx console directly via WriteConsoleInput (no window focus needed).
# Usage: .\tui-send.ps1 -Pid 1234 -Text "/status" [-Enter]
param(
  [int]$TargetPid,
  [string]$Text = '',
  [string]$File = '',
  [switch]$Enter,
  [switch]$CtrlC,
  [string]$Key = ''   # 按虚拟键名发按键：pgup / pgdn / up / down / left / right
)

if ($File) {
  $Text = [IO.File]::ReadAllText($File, [Text.Encoding]::UTF8)
  Write-Output ("text-chars=" + $Text.Length + " first=" + [int][char]$Text[0])
}

$src = @'
using System;
using System.Runtime.InteropServices;

public class ConsoleKeyInjector {
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool FreeConsole();
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool AttachConsole(uint pid);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)] static extern bool WriteConsoleInputW(IntPtr h, [In] INPUT_RECORD[] buf, uint len, out uint written);

    [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
    static extern IntPtr CreateFileW(string name, uint access, uint share, IntPtr sa, uint disp, uint flags, IntPtr tmpl);

    // CharSet=Unicode is load-bearing: with the default (Ansi) every char in the record is
    // round-tripped through the system code page, so CJK arrives as raw GBK bytes and the UI
    // shows mojibake. (This was a bug in this helper, not in mcx.)
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    public struct KEY_EVENT_RECORD {
        public int bKeyDown;
        public ushort wRepeatCount;
        public ushort wVirtualKeyCode;
        public ushort wVirtualScanCode;
        public char UnicodeChar;
        public uint dwControlKeyState;
    }

    [StructLayout(LayoutKind.Explicit)]
    public struct INPUT_RECORD {
        [FieldOffset(0)] public ushort EventType;
        [FieldOffset(4)] public KEY_EVENT_RECORD KeyEvent;
    }

    const int STD_INPUT_HANDLE = -10;

    public static string InjectKey(uint pid, ushort vk, bool ctrl) {
        FreeConsole();
        if (!AttachConsole(pid)) return "attach-failed:" + Marshal.GetLastWin32Error();
        IntPtr h = CreateFileW("CONIN$", 0x80000000u | 0x40000000u, 0x3u, IntPtr.Zero, 3u, 0u, IntPtr.Zero);
        if (h == IntPtr.Zero || h == new IntPtr(-1)) { int e2 = Marshal.GetLastWin32Error(); FreeConsole(); return "conin-failed:" + e2; }
        INPUT_RECORD[] recs = new INPUT_RECORD[2];
        for (int i = 0; i < 2; i++) {
            recs[i] = new INPUT_RECORD();
            recs[i].EventType = 1;
            recs[i].KeyEvent.bKeyDown = (i == 0) ? 1 : 0;
            recs[i].KeyEvent.wRepeatCount = 1;
            recs[i].KeyEvent.wVirtualKeyCode = vk;
            recs[i].KeyEvent.wVirtualScanCode = 0;
            recs[i].KeyEvent.UnicodeChar = '\0';
            recs[i].KeyEvent.dwControlKeyState = ctrl ? 0x0008u : 0u;
        }
        uint written = 0;
        bool ok = WriteConsoleInputW(h, recs, 2, out written);
        int err = ok ? 0 : Marshal.GetLastWin32Error();
        CloseHandle(h);
        FreeConsole();
        return ok ? ("ok:" + written) : ("write-failed:" + err);
    }

    public static string InjectCtrlC(uint pid) {
        FreeConsole();
        if (!AttachConsole(pid)) return "attach-failed:" + Marshal.GetLastWin32Error();
        IntPtr h = CreateFileW("CONIN$", 0x80000000u | 0x40000000u, 0x3u, IntPtr.Zero, 3u, 0u, IntPtr.Zero);
        if (h == IntPtr.Zero || h == new IntPtr(-1)) { int e2 = Marshal.GetLastWin32Error(); FreeConsole(); return "conin-failed:" + e2; }
        INPUT_RECORD[] recs = new INPUT_RECORD[2];
        for (int i = 0; i < 2; i++) {
            recs[i] = new INPUT_RECORD();
            recs[i].EventType = 1;
            recs[i].KeyEvent.bKeyDown = (i == 0) ? 1 : 0;
            recs[i].KeyEvent.wRepeatCount = 1;
            recs[i].KeyEvent.wVirtualKeyCode = 0x43; // 'C'
            recs[i].KeyEvent.wVirtualScanCode = 0x2E;
            recs[i].KeyEvent.UnicodeChar = '\u0003';
            recs[i].KeyEvent.dwControlKeyState = 0x0008; // LEFT_CTRL_PRESSED
        }
        uint written = 0;
        bool ok = WriteConsoleInputW(h, recs, 2, out written);
        int err = ok ? 0 : Marshal.GetLastWin32Error();
        CloseHandle(h);
        FreeConsole();
        return ok ? ("ok:" + written) : ("write-failed:" + err);
    }

    public static string Inject(uint pid, string text, bool pressEnter) {
        FreeConsole();
        if (!AttachConsole(pid)) return "attach-failed:" + Marshal.GetLastWin32Error();
        // After attaching, the inherited standard handles are invalid; open the
        // console input device directly.
        IntPtr h = CreateFileW("CONIN$", 0x80000000u | 0x40000000u, 0x3u, IntPtr.Zero, 3u, 0u, IntPtr.Zero);
        if (h == IntPtr.Zero || h == new IntPtr(-1)) {
            int e = Marshal.GetLastWin32Error();
            FreeConsole();
            return "conin-failed:" + e;
        }
        var recs = new System.Collections.Generic.List<INPUT_RECORD>();
        foreach (char c in text) {
            recs.Add(Make(c, true));
            recs.Add(Make(c, false));
        }
        if (pressEnter) {
            char cr = '\r';
            recs.Add(Make(cr, true));
            recs.Add(Make(cr, false));
        }
        uint written = 0;
        bool ok = WriteConsoleInputW(h, recs.ToArray(), (uint)recs.Count, out written);
        int err = ok ? 0 : Marshal.GetLastWin32Error();
        CloseHandle(h);
        FreeConsole();
        return ok ? ("ok:" + written) : ("write-failed:" + err);
    }

    static INPUT_RECORD Make(char c, bool down) {
        INPUT_RECORD r = new INPUT_RECORD();
        r.EventType = 1; // KEY_EVENT
        r.KeyEvent.bKeyDown = down ? 1 : 0;
        r.KeyEvent.wRepeatCount = 1;
        r.KeyEvent.UnicodeChar = c;
        r.KeyEvent.wVirtualKeyCode = (ushort)CharToVk(c);
        r.KeyEvent.wVirtualScanCode = 0;
        r.KeyEvent.dwControlKeyState = 0;
        return r;
    }

    static int CharToVk(char c) {
        if (c == '\r') return 0x0D;
        if (c == '\n') return 0x0A;
        if (c == '\b') return 0x08;
        if (c == '\t') return 0x09;
        if (c >= 'a' && c <= 'z') return 0x41 + (c - 'a');
        if (c >= 'A' && c <= 'Z') return 0x41 + (c - 'A');
        if (c >= '0' && c <= '9') return 0x30 + (c - '0');
        return 0;
    }
}
'@

if (-not ('ConsoleKeyInjector' -as [type])) {
  Add-Type -TypeDefinition $src -Language CSharp
}

$vkmap = @{ pgup=0x21; pgdn=0x22; up=0x26; down=0x25; left=0x25; right=0x27; end=0x23; home=0x24 }
# 修正：up=0x26 是 VK_UP，down=0x28
$vkmap['up'] = 0x26; $vkmap['down'] = 0x28
$ok = if ($CtrlC) { [ConsoleKeyInjector]::InjectCtrlC([uint32]$TargetPid) }
      elseif ($Key -and $vkmap.ContainsKey($Key.ToLower())) { [ConsoleKeyInjector]::InjectKey([uint32]$TargetPid, [uint16]$vkmap[$Key.ToLower()], $false) }
      else { [ConsoleKeyInjector]::Inject([uint32]$TargetPid, $Text, [bool]$Enter) }
Write-Output ("inject=" + $ok)
