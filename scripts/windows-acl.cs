using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

// DACL and SACL as they are on disk. Get-Acl and Set-Acl go through calls that work out and
// write inheritance marks. Microsoft advises against SetKernelObjectSecurity for files, since it
// does not do that, which is the point here. The caller checks what it wrote.
public static class HoddRawAcl
{
    private const uint DaclAndSacl = 0x4 | 0x8;
    private const uint ReadControl = 0x20000;
    private const uint WriteDac = 0x40000;
    private const uint AccessSystemSecurity = 0x1000000;
    private const uint ShareAll = 7;
    private const uint OpenExisting = 3;
    private const uint BackupSemantics = 0x2000000;
    private const int SeSecurityPrivilege = 8;
    private const int InsufficientBuffer = 122;

    [DllImport("ntdll.dll")]
    private static extern int RtlAdjustPrivilege(int privilege,
        [MarshalAs(UnmanagedType.U1)] bool enable, [MarshalAs(UnmanagedType.U1)] bool thread,
        [MarshalAs(UnmanagedType.U1)] out bool previous);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafeFileHandle CreateFileW(string name, uint access, uint share,
        IntPtr security, uint disposition, uint flags, IntPtr template);

    [DllImport("advapi32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetKernelObjectSecurity(SafeFileHandle handle, uint information,
        byte[] descriptor);

    [DllImport("advapi32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetKernelObjectSecurity(SafeFileHandle handle, uint information,
        [Out] byte[] descriptor, uint length, out uint needed);

    private static SafeFileHandle Open(string path, uint access)
    {
        // Only the open needs the privilege. The process goes on to other tests without it.
        Adjust(true, out bool previous);
        try
        {
            var handle = CreateFileW(path, access | ReadControl | AccessSystemSecurity, ShareAll,
                IntPtr.Zero, OpenExisting, BackupSemantics, IntPtr.Zero);
            if (handle.IsInvalid)
                throw new Win32Exception(Marshal.GetLastWin32Error());
            return handle;
        }
        finally
        {
            Adjust(previous, out _);
        }
    }

    private static void Adjust(bool enable, out bool previous)
    {
        int status = RtlAdjustPrivilege(SeSecurityPrivilege, enable, false, out previous);
        if (status != 0)
            throw new IOException($"RtlAdjustPrivilege returned 0x{status:X8}");
    }

    public static void Set(string path, byte[] descriptor)
    {
        using var handle = Open(path, WriteDac);
        if (!SetKernelObjectSecurity(handle, DaclAndSacl, descriptor))
            throw new Win32Exception(Marshal.GetLastWin32Error());
    }

    public static byte[] Get(string path)
    {
        using var handle = Open(path, 0);
        if (GetKernelObjectSecurity(handle, DaclAndSacl, null, 0, out uint needed))
            throw new IOException("GetKernelObjectSecurity returned nothing");
        int error = Marshal.GetLastWin32Error();
        if (error != InsufficientBuffer)
            throw new Win32Exception(error);
        byte[] descriptor = new byte[needed];
        if (!GetKernelObjectSecurity(handle, DaclAndSacl, descriptor, needed, out _))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        return descriptor;
    }
}
