using System;
using System.IO;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Threading;

public static class Probe {
    public struct Rect {
        public int left, top, right, bottom;
        public int Width => right - left;
        public int Height => bottom - top;
    }
    public struct Point { public int x, y; }
    struct Msg { public IntPtr hwnd; public uint msg; public UIntPtr wp; public IntPtr lp; public uint time; public Point pt; public uint flags; }
    delegate bool EnumFn(IntPtr h, IntPtr data);
    delegate void EventFn(IntPtr hook, uint evt, IntPtr h, int obj, int child, uint tid, uint time);
    [DllImport("user32")] static extern bool EnumWindows(EnumFn fn, IntPtr data);
    [DllImport("user32")] static extern uint GetWindowThreadProcessId(IntPtr h, out int id);
    [DllImport("user32")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32")] static extern bool GetWindowRect(IntPtr h, out Rect r);
    [DllImport("user32")] static extern bool GetWindowDisplayAffinity(IntPtr h, out uint affinity);
    [DllImport("user32")] static extern IntPtr GetWindowLongPtrW(IntPtr h, int which);
    [DllImport("user32")] static extern IntPtr SetWinEventHook(uint from, uint to, IntPtr mod, EventFn fn, uint pid, uint tid, uint flags);
    [DllImport("user32")] static extern bool UnhookWinEvent(IntPtr hook);
    [DllImport("user32")] static extern bool PeekMessageW(out Msg msg, IntPtr hwnd, uint min, uint max, uint remove);
    [DllImport("user32")] static extern IntPtr DispatchMessageW(ref Msg msg);
    [DllImport("user32")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32")] public static extern bool ShowWindowAsync(IntPtr h, int mode);
    [DllImport("user32")] public static extern bool SetProcessDPIAware();
    [DllImport("user32")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32")] static extern IntPtr WindowFromPoint(Point p);
    [DllImport("user32")] static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
    [DllImport("user32")] static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);
    [DllImport("winmm")] static extern uint timeBeginPeriod(uint period);
    [DllImport("winmm")] static extern uint timeEndPeriod(uint period);
    static int pid;
    static IntPtr main, other;
    static Thread thread;
    static volatile bool stop;
    public static volatile string Phase = "before";
    public static Rect Bounds(IntPtr h) {
        GetWindowRect(h, out var r);
        return r;
    }
    public static int Owner(IntPtr h) {
        GetWindowThreadProcessId(h, out var owner);
        return owner;
    }
    public static bool Panel(IntPtr h) {
        if (h == main || h == IntPtr.Zero || Owner(h) != pid) return false;
        var r = Bounds(h);
        return r.Width >= 72 && r.Width < 640 && r.Height >= 55 && r.Height < 750;
    }
    public static IntPtr Bar() {
        var bar = IntPtr.Zero;
        EnumWindows((h, _) => {
            if (!IsWindowVisible(h) || !Panel(h)) return true;
            bar = h;
            return false;
        }, IntPtr.Zero);
        return bar;
    }
    public static string Role(IntPtr h) => h == main ? "main" : h == other ? "other" : Panel(h) ? "bar" : "unknown";
    public static string Click(IntPtr target, int x, int y) {
        SetCursorPos(x,y);
        Thread.Sleep(120);
        var hit = WindowFromPoint(new Point { x = x, y = y });
        if (hit != target) throw new InvalidOperationException($"Expected {target} at {x},{y}, got {hit}");
        mouse_event(2, 0, 0, 0, UIntPtr.Zero);
        Thread.Sleep(55);
        mouse_event(4, 0, 0, 0, UIntPtr.Zero);
        return $"clicked {hit} at {x},{y}";
    }
    public static bool Focus(IntPtr target) {
        keybd_event(0x12, 0, 0, UIntPtr.Zero);
        bool ok = SetForegroundWindow(target);
        keybd_event(0x12, 0, 2, UIntPtr.Zero);
        return ok;
    }
    public static void Rapid(int delay) {
        Focus(other);
        var start = Stopwatch.GetTimestamp();
        while (Stopwatch.GetElapsedTime(start).TotalMilliseconds < delay) Thread.SpinWait(50);
        Focus(main);
    }
    public static void Start(IntPtr app, IntPtr peer, string path) {
        main = app;
        pid = Owner(app);
        other = peer;
        thread = new Thread(() => {
            using var trace = new StreamWriter(Path.Combine(path, "trace.csv")) { AutoFlush = true };
            using var events = new StreamWriter(Path.Combine(path, "events.csv")) { AutoFlush = true };
            trace.WriteLine("ms,phase,foreground,role,main,visible,bar,left,top,width,height,style,affinity");
            events.WriteLine("ms,phase,event,hwnd,role");
            var origin = Environment.TickCount64;
            EventFn callback = (_, evt, h, obj, child, tid, time) => {
                if (evt != 3 && (obj != 0 || child != 0 || Owner(h) != pid)) return;
                events.WriteLine($"{(int)(time - (uint)origin)},{Phase},{evt},{h},{Role(h)}");
            };
            var fg = SetWinEventHook(3, 3, IntPtr.Zero, callback, 0, 0, 0);
            var shown = SetWinEventHook(0x8002, 0x8003, IntPtr.Zero, callback, (uint)pid, 0, 0);
            timeBeginPeriod(1);
            while (!stop) {
                while (PeekMessageW(out var msg, IntPtr.Zero, 0, 0, 1)) DispatchMessageW(ref msg);
                var front = GetForegroundWindow();
                var bar = Bar();
                var r = Bounds(bar);
                var style = GetWindowLongPtrW(bar, -20);
                var protection = GetWindowDisplayAffinity(bar, out var affinity) ? (int)affinity : -1;
                trace.WriteLine($"{Environment.TickCount64 - origin},{Phase},{front},{Role(front)},{main},{IsWindowVisible(main)},{bar},{r.left},{r.top},{r.Width},{r.Height},{style:x},{protection}");
                Thread.Sleep(5);
            }
            timeEndPeriod(1);
            UnhookWinEvent(fg);
            UnhookWinEvent(shown);
            GC.KeepAlive(callback);
        }) { IsBackground = true };
        thread.Start();
    }
    public static void Stop() {
        stop = true;
        thread?.Join();
    }
}
