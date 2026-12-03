$ErrorActionPreference = 'Continue'
$src = @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class AfUnixProbe {
    [StructLayout(LayoutKind.Sequential)]
    public struct SockAddrUn { public ushort family; [MarshalAs(UnmanagedType.ByValArray, SizeConst=108)] public byte[] path; }
    [DllImport("ws2_32.dll")] public static extern int WSAStartup(short ver, out WSADATA d);
    [StructLayout(LayoutKind.Sequential)] public struct WSADATA { public short wVersion; public short wHighVersion; [MarshalAs(UnmanagedType.ByValArray, SizeConst=8)] public byte[] extra; }
    [DllImport("ws2_32.dll")] public static extern IntPtr socket(int af, int type, int proto);
    [DllImport("ws2_32.dll")] public static extern int connect(IntPtr s, ref SockAddrUn addr, int len);
    [DllImport("ws2_32.dll")] public static extern int send(IntPtr s, byte[] buf, int len, int flags);
    [DllImport("ws2_32.dll")] public static extern int recv(IntPtr s, byte[] buf, int len, int flags);
    [DllImport("ws2_32.dll")] public static extern int closesocket(IntPtr s);
    [DllImport("ws2_32.dll")] public static extern int WSAGetLastError();
    public static string Run(string path) {
        WSADATA d; int rc = WSAStartup(0x0202, out d); if (rc != 0) return "WSAStartup rc=" + rc;
        IntPtr s = socket(1, 1, 0); if (s == IntPtr.Zero || s == (IntPtr)(-1)) return "socket err " + WSAGetLastError();
        SockAddrUn a = new SockAddrUn(); a.family = 1; a.path = new byte[108];
        byte[] pb = Encoding.UTF8.GetBytes(path); Array.Copy(pb, a.path, Math.Min(pb.Length, 108));
        rc = connect(s, ref a, Marshal.SizeOf(typeof(SockAddrUn)));
        if (rc != 0) return "connect err " + WSAGetLastError();
        byte[] req = Encoding.ASCII.GetBytes("health\n");
        send(s, req, req.Length, 0);
        byte[] buf = new byte[262144]; int total = 0; int n;
        var deadline = Environment.TickCount + 5000;
        try {
            while (Environment.TickCount < deadline) { n = recv(s, buf, buf.Length, 0); if (n <= 0) break; total += n; }
        } catch {}
        closesocket(s);
        return "connected recv_total=" + total;
    }
}
"@
Add-Type -TypeDefinition $src
[AfUnixProbe]::Run('C:\ProgramData\fleetd\flagship.sock')
