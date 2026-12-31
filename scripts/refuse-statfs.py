"""refuse-statfs.py COMMAND [ARGUMENT...]: run COMMAND with statfs(2) refused, on Linux x86-64.

For scripts/lint.sh where bwrap cannot hide the host's mounts. PowerShell 7.2 calls statfs on
every mounted filesystem at startup, and on a network mount whose server is down that call
waits. PowerShell starts all the same when it is refused. The refusal is a seccomp filter: it
needs no privilege, only takes something away, and holds for everything COMMAND starts.
fstatfs(2) still works.
"""

import ctypes
import errno
import os
import struct
import sys

PR_SET_SECCOMP, PR_SET_NO_NEW_PRIVS, SECCOMP_MODE_FILTER = 22, 38, 2
LOAD, JUMP_IF_EQUAL, RETURN = 0x20, 0x15, 0x06
SECCOMP_RET_ALLOW, SECCOMP_RET_ERRNO = 0x7FFF0000, 0x00050000
AUDIT_ARCH_X86_64, SYS_STATFS = 0xC000003E, 137
# Offsets in struct seccomp_data.
CALL_NUMBER, ARCHITECTURE = 0, 4

# (operation, instructions to skip if equal, if not, operand)
FILTER = [
    (LOAD, 0, 0, ARCHITECTURE),
    (JUMP_IF_EQUAL, 0, 3, AUDIT_ARCH_X86_64),
    (LOAD, 0, 0, CALL_NUMBER),
    (JUMP_IF_EQUAL, 0, 1, SYS_STATFS),
    (RETURN, 0, 0, SECCOMP_RET_ERRNO | errno.EACCES),
    (RETURN, 0, 0, SECCOMP_RET_ALLOW),
]


class Program(ctypes.Structure):
    _fields_ = [("length", ctypes.c_ushort), ("filter", ctypes.c_void_p)]


def main():
    if len(sys.argv) < 2:
        sys.exit("usage: refuse-statfs.py COMMAND [ARGUMENT...]")
    if sys.platform != "linux" or os.uname().machine != "x86_64":
        sys.exit("refuse-statfs.py: only for Linux x86-64")
    code = b"".join(struct.pack("HBBI", *instruction) for instruction in FILTER)
    buffer = ctypes.create_string_buffer(code, len(code))
    program = Program(len(FILTER), ctypes.addressof(buffer))
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 or (
        libc.prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, ctypes.byref(program), 0, 0) != 0
    ):
        sys.exit(f"refuse-statfs.py: no filter: {os.strerror(ctypes.get_errno())}")
    os.execvp(sys.argv[1], sys.argv[1:])


main()
