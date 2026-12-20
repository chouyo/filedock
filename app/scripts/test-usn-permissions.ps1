# Probe USN access as an unelevated user on the volume containing Directory.
# Creates and removes a uniquely named test directory inside Directory.
param(
    [Parameter(Mandatory = $true)]
    [string]$Directory
)

$ErrorActionPreference = "Stop"
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "Run this probe without administrator privileges."
}
if (-not (Test-Path -LiteralPath $Directory -PathType Container)) {
    throw "Directory does not exist: $Directory"
}

$source = @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

public static class FileDockUsnPermissionProbe {
    const uint QueryJournal = 0x000900f4;
    const uint ReadUnprivilegedJournal = 0x000903ab;
    const uint DataChange = 0x00000007;
    const uint Create = 0x00000100;
    const uint Delete = 0x00000200;
    const uint RenameOld = 0x00001000;
    const uint RenameNew = 0x00002000;

    [StructLayout(LayoutKind.Sequential)]
    struct FileInformation {
        public uint Attributes, CreationLow, CreationHigh, AccessLow, AccessHigh;
        public uint WriteLow, WriteHigh, VolumeSerial, SizeHigh, SizeLow, Links;
        public uint IndexHigh, IndexLow;
    }

    [StructLayout(LayoutKind.Explicit, Size = 24)]
    struct FileIdDescriptor {
        [FieldOffset(0)] public uint Size;
        [FieldOffset(4)] public int Type;
        [FieldOffset(8)] public ulong Id;
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern SafeFileHandle CreateFile(string path, uint access, uint share,
        IntPtr security, uint creation, uint flags, IntPtr template);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(SafeFileHandle handle, uint code,
        byte[] input, uint inputSize, [Out] byte[] output, uint outputSize,
        out uint returned, IntPtr overlapped);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool GetFileInformationByHandle(SafeFileHandle handle, out FileInformation info);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern SafeFileHandle OpenFileById(SafeFileHandle volumeHint, ref FileIdDescriptor id,
        uint access, uint share, IntPtr security, uint flags);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern uint GetFinalPathNameByHandle(SafeFileHandle handle, StringBuilder path,
        uint size, uint flags);

    static SafeFileHandle Open(string path, uint access) {
        var handle = CreateFile(path, access, 7, IntPtr.Zero, 3, 0x02000000, IntPtr.Zero);
        if (handle.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateFile failed");
        return handle;
    }

    static ulong FileId(SafeFileHandle handle) {
        FileInformation info;
        if (!GetFileInformationByHandle(handle, out info))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "GetFileInformationByHandle failed");
        return ((ulong)info.IndexHigh << 32) | info.IndexLow;
    }

    static string PathById(SafeFileHandle hint, ulong id) {
        var descriptor = new FileIdDescriptor { Size = 24, Type = 0, Id = id };
        using (var handle = OpenFileById(hint, ref descriptor, 0x80, 7, IntPtr.Zero, 0x02000000)) {
            if (handle.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error(), "OpenFileById failed");
            var path = new StringBuilder(32768);
            uint length = GetFinalPathNameByHandle(handle, path, (uint)path.Capacity, 0);
            if (length == 0) throw new Win32Exception(Marshal.GetLastWin32Error(), "GetFinalPathNameByHandle failed");
            if (length >= path.Capacity) throw new InvalidOperationException("Resolved path is too long");
            return path.ToString();
        }
    }

    static byte[] Query(SafeFileHandle directory) {
        var output = new byte[80];
        uint returned;
        if (!DeviceIoControl(directory, QueryJournal, null, 0, output, (uint)output.Length, out returned, IntPtr.Zero))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "FSCTL_QUERY_USN_JOURNAL failed");
        if (returned < 24) throw new InvalidOperationException("Incomplete journal metadata");
        return output;
    }

    struct Record {
        public ulong Parent;
        public uint Reason;
        public int NameBytes;
    }

    static List<Record> Read(SafeFileHandle directory, ulong journal, long start, long end, ulong id) {
        var records = new List<Record>();
        var input = new byte[40];
        BitConverter.GetBytes(UInt32.MaxValue).CopyTo(input, 8);
        BitConverter.GetBytes(journal).CopyTo(input, 32);
        var output = new byte[65536];
        for (int batch = 0; start < end && batch < 1000; batch++) {
            BitConverter.GetBytes(start).CopyTo(input, 0);
            uint returned;
            if (!DeviceIoControl(directory, ReadUnprivilegedJournal, input, (uint)input.Length,
                output, (uint)output.Length, out returned, IntPtr.Zero))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "FSCTL_READ_UNPRIVILEGED_USN_JOURNAL failed");
            if (returned < 8) throw new InvalidOperationException("Incomplete journal response");
            long next = BitConverter.ToInt64(output, 0);
            if (next <= start) throw new InvalidOperationException("Journal read did not advance");
            for (int pos = 8; pos < returned;) {
                if (returned - pos < 8) throw new InvalidOperationException("Truncated record header");
                int length = BitConverter.ToInt32(output, pos);
                if (length < 8 || length > returned - pos) throw new InvalidOperationException("Invalid record length");
                int version = BitConverter.ToUInt16(output, pos + 4);
                if (version == 2 && length >= 60 && BitConverter.ToUInt64(output, pos + 8) == id) {
                    long usn = BitConverter.ToInt64(output, pos + 24);
                    if (usn < end) records.Add(new Record {
                        Parent = BitConverter.ToUInt64(output, pos + 16),
                        Reason = BitConverter.ToUInt32(output, pos + 40),
                        NameBytes = BitConverter.ToUInt16(output, pos + 56)
                    });
                }
                pos += length;
            }
            start = next;
        }
        if (start < end) throw new InvalidOperationException("Journal read exceeded batch limit");
        return records;
    }

    public static void Run(string parentDirectory) {
        string directory = Path.Combine(Path.GetFullPath(parentDirectory), "filedock-usn-probe-" + Guid.NewGuid().ToString("N"));
        string original = Path.Combine(directory, "original.tmp");
        string renamed = Path.Combine(directory, "renamed.tmp");
        if (Directory.Exists(directory)) throw new IOException("Probe directory already exists");
        Directory.CreateDirectory(directory);
        try {
            using (var root = Open(directory, 1)) {
                ulong parentId = FileId(root);
                byte[] before = Query(root);
                ulong journal = BitConverter.ToUInt64(before, 0);
                long start = BitConverter.ToInt64(before, 16);
                using (var file = new FileStream(original, FileMode.CreateNew, FileAccess.Write, FileShare.ReadWrite | FileShare.Delete)) {
                    file.WriteByte(42);
                }
                ulong id;
                using (var file = Open(original, 0x80)) id = FileId(file);
                string resolved = PathById(root, id);
                if (!resolved.EndsWith("\\original.tmp", StringComparison.OrdinalIgnoreCase))
                    throw new InvalidOperationException("OpenFileById resolved a different file");
                File.AppendAllText(original, "changed");
                File.Move(original, renamed);
                File.Delete(renamed);
                byte[] after = Query(root);
                if (journal != BitConverter.ToUInt64(after, 0))
                    throw new InvalidOperationException("Journal changed during the probe");
                var records = Read(root, journal, start, BitConverter.ToInt64(after, 16), id);
                uint reasons = 0;
                bool parentMatches = false;
                int namesPresent = 0;
                foreach (var record in records) {
                    reasons |= record.Reason;
                    parentMatches |= record.Parent == parentId;
                    if (record.NameBytes != 0) namesPresent++;
                }
                uint expected = Create | Delete | RenameOld | RenameNew;
                if ((reasons & expected) != expected || (reasons & DataChange) == 0 || !parentMatches)
                    throw new InvalidOperationException("Missing expected create, modification, rename, delete, or parent reference records");
                string resolvedParent = PathById(root, parentId);
                if (!resolvedParent.EndsWith(Path.GetFileName(directory), StringComparison.OrdinalIgnoreCase))
                    throw new InvalidOperationException("OpenFileById resolved a different parent");
                Console.WriteLine("Unelevated journal query and read: passed");
                Console.WriteLine("Create, modify, rename and delete records, including parent ID: passed");
                Console.WriteLine("OpenFileById for existing file and parent: passed");
                Console.WriteLine("Matching records: {0}; records with names: {1}", records.Count, namesPresent);
                Console.WriteLine("This probe does not establish complete replay correctness.");
            }
        } finally {
            if (File.Exists(original)) File.Delete(original);
            if (File.Exists(renamed)) File.Delete(renamed);
            Directory.Delete(directory);
        }
    }
}
'@

if (-not ("FileDockUsnPermissionProbe" -as [type])) {
    Add-Type -TypeDefinition $source
}
[FileDockUsnPermissionProbe]::Run((Resolve-Path -LiteralPath $Directory).ProviderPath)
