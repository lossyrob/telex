"""Disposable x64 host: keep the upgrade's Windows job open until stdin closes."""
import ctypes as ct
import json
import subprocess
import sys
from ctypes import wintypes as wt


def checked(result, function, args):
    if not result:
        raise ct.WinError(ct.get_last_error())
    return result


kernel = ct.WinDLL("kernel32", use_last_error=True)
kernel.CreateJobObjectW.restype = wt.HANDLE
kernel.CreateJobObjectW.errcheck = checked
kernel.SetInformationJobObject.argtypes = [wt.HANDLE, ct.c_int, wt.LPVOID, wt.DWORD]
kernel.SetInformationJobObject.errcheck = checked
kernel.AssignProcessToJobObject.argtypes = [wt.HANDLE, wt.HANDLE]
kernel.AssignProcessToJobObject.errcheck = checked
kernel.GetCurrentProcess.restype = wt.HANDLE
job = kernel.CreateJobObjectW(None, None)
# x64 JOBOBJECT_EXTENDED_LIMIT_INFORMATION; BasicLimitInformation.LimitFlags.
assert ct.sizeof(ct.c_void_p) == 8
limits = ct.create_string_buffer(144)
wt.DWORD.from_buffer(limits, 16).value = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
kernel.SetInformationJobObject(job, 9, limits, ct.sizeof(limits))
kernel.AssignProcessToJobObject(job, kernel.GetCurrentProcess())
result = subprocess.run(sys.argv[1:], stdin=subprocess.DEVNULL, capture_output=True,
                        timeout=60, check=True)
assert json.loads(result.stdout)["station_intent_reconcile"]["attempted"]
print("successor started", flush=True)
sys.stdin.read()
