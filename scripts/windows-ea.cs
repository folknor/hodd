using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

public static class HoddSmokeEa
{
    [StructLayout(LayoutKind.Sequential)]
    private struct IoStatus
    {
        public IntPtr Status;
        public UIntPtr Information;
    }

    [DllImport("ntdll.dll")]
    private static extern int NtSetEaFile(SafeFileHandle handle, out IoStatus status,
        byte[] buffer, uint length);

    [DllImport("ntdll.dll")]
    private static extern int NtQueryEaFile(SafeFileHandle handle, out IoStatus status,
        [Out] byte[] buffer, uint length, byte singleEntry, byte[] list, uint listLength,
        IntPtr index, byte restartScan);

    private const string Name = "HODD.PROBE";
    private const string Value = "extended attribute bytes";

    public static void Set(string path)
    {
        // FILE_FULL_EA_INFORMATION. The name terminator separates name and value.
        byte[] data = new byte[8 + Name.Length + 1 + Value.Length];
        data[5] = (byte)Name.Length;
        data[6] = (byte)Value.Length;
        Encoding.ASCII.GetBytes(Name, 0, Name.Length, data, 8);
        Encoding.ASCII.GetBytes(Value, 0, Value.Length, data, 9 + Name.Length);
        using var file = File.Open(path, FileMode.Open, FileAccess.ReadWrite, FileShare.Read);
        int result = NtSetEaFile(file.SafeFileHandle, out _, data, (uint)data.Length);
        if (result != 0)
            throw new IOException($"NtSetEaFile returned 0x{result:X8}");
    }

    public static bool HasProbe(string path)
    {
        // FILE_GET_EA_INFORMATION asks for the fixture entry by name.
        byte[] list = new byte[5 + Name.Length + 1];
        list[4] = (byte)Name.Length;
        Encoding.ASCII.GetBytes(Name, 0, Name.Length, list, 5);
        byte[] data = new byte[1024];
        using var file = File.Open(path, FileMode.Open, FileAccess.Read, FileShare.Read);
        int result = NtQueryEaFile(file.SafeFileHandle, out var status, data, (uint)data.Length, 1,
            list, (uint)list.Length, IntPtr.Zero, 1);
        if (result != 0)
            throw new IOException($"NtQueryEaFile returned 0x{result:X8}");
        int nameLength = data[5];
        int valueLength = BitConverter.ToUInt16(data, 6);
        return status.Information.ToUInt64() >= (ulong)(9 + nameLength + valueLength)
            && Encoding.ASCII.GetString(data, 8, nameLength) == Name
            && Encoding.ASCII.GetString(data, 9 + nameLength, valueLength) == Value;
    }
}
