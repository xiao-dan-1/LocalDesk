"""Verify one FFI library or the complete set of native APK entries."""
import re
import struct
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

FFI = "liblocaldesk_ffi.so"


def require(condition, message):
    if not condition:
        raise SystemExit(f"FAIL: {message}")


def inspect(path):
    def read(*args):
        return subprocess.check_output([*args, path], text=True)

    name = path.name
    require("AArch64" in read("readelf", "-h", "-W"), f"{name} not AArch64")
    loads = [line.split()[-1] for line in read("readelf", "-lW").splitlines()
             if line.strip().startswith("LOAD ")]
    print(name, "LOAD", loads)
    require(loads and set(loads) == {"0x4000"}, f"{name} LOAD alignment {loads}")
    if name == FFI:
        needed = re.findall(r"NEEDED.*?\[(.*?)\]", read("readelf", "-dW"))
        exports = read("nm", "-D", "--defined-only").count("uniffi_")
        print(name, "NEEDED", needed, "uniffi_ exports", exports)
        require(set(needed) == {"libdl.so", "libc.so"}, f"unexpected NEEDED {needed}")
        require(exports > 0, "no UniFFI exports")


def apk(path):
    seen = set()
    with zipfile.ZipFile(path) as archive, tempfile.TemporaryDirectory() as temp, path.open("rb") as stream:
        for item in archive.infolist():
            entry = item.filename
            if not entry.startswith("lib/") or not entry.endswith(".so"):
                continue
            name = Path(entry).name
            require(entry == f"lib/arm64-v8a/{name}" and name not in seen, f"ABI or duplicate {entry}")
            seen.add(name)
            stream.seek(item.header_offset)
            magic, method, n, extra = struct.unpack("<4s4xH16xHH", stream.read(30))
            offset = item.header_offset + 30 + n + extra
            require(magic == b"PK\x03\x04" and method == item.compress_type == 0, f"{entry} not STORED")
            require(offset % 16384 == 0, f"{entry} ZIP offset {offset}")
            print(entry, "STORED offset", offset)
            target = Path(temp) / name
            target.write_bytes(archive.read(item))
            inspect(target)
    require({FFI, "libjnidispatch.so"} <= seen, f"missing required libraries: found {seen}")


file = Path(sys.argv[1])
(apk if file.suffix == ".apk" else inspect)(file)
