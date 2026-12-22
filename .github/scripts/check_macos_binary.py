"""Checks a cross-built macOS executable without a Mac.

Reads the Mach-O file directly and fails unless it is a 64-bit executable for the expected
architecture with the expected minimum macOS version, loads only the allowed system
libraries, imports from each stub library in deploy/macos/stubs exactly the symbols the
stub lists, and, on arm64, where macOS runs only signed code, carries an ad-hoc code
signature whose page hashes match the file. zig signs only arm64 executables; Intel Macs
run unsigned ones.

Usage: check_macos_binary.py --arch arm64|x86_64 --minos 12.0 --stubs DIR BINARY...
"""

from __future__ import annotations

import argparse
import hashlib
import re
import struct
import sys
from pathlib import Path

CPU = {"arm64": 0x0100000C, "x86_64": 0x01000007}
MH_MAGIC_64 = 0xFEEDFACF
MH_EXECUTE = 2
LC_SYMTAB = 0x2
LC_LOAD_DYLIB = 0xC
LC_CODE_SIGNATURE = 0x1D
LC_BUILD_VERSION = 0x32
LC_REQ_DYLD = 0x80000000
PLATFORM_MACOS = 1
N_TYPE = 0x0E
N_UNDF = 0x0
N_EXT = 0x01
CSMAGIC_EMBEDDED_SIGNATURE = 0xFADE0CC0
CSMAGIC_CODEDIRECTORY = 0xFADE0C02
CS_ADHOC = 0x2
CS_HASHTYPE_SHA256 = 2
LIBSYSTEM = "/usr/lib/libSystem.B.dylib"


def fail(binary: Path, message: str) -> None:
    raise SystemExit(f"{binary}: {message}")


def stub_libraries(stubs: Path) -> dict[str, set[str]]:
    out: dict[str, set[str]] = {}
    for tbd in sorted(stubs.rglob("*.tbd")):
        text = tbd.read_text()
        name = re.search(r"^install-name:\s*'([^']+)'", text, re.MULTILINE)
        if name is None:
            raise SystemExit(f"{tbd}: no install-name")
        symbols: set[str] = set()
        for block in re.findall(r"symbols:\s*\[([^\]]*)\]", text):
            symbols.update(s.strip() for s in block.split(",") if s.strip())
        out[name.group(1)] = symbols
    return out


def cstring(data: bytes, start: int) -> str:
    end = data.index(b"\0", start)
    return data[start:end].decode()


def check(
    binary: Path, arch: str, minos: str, stubs: dict[str, set[str]]
) -> dict[str, set[str]]:
    data = binary.read_bytes()
    magic, cpu, _sub, filetype, ncmds, _size, _flags, _res = struct.unpack_from(
        "<IiiIIIII", data, 0
    )
    if magic != MH_MAGIC_64:
        fail(binary, "not a 64-bit little-endian Mach-O file")
    if cpu != CPU[arch]:
        fail(binary, f"CPU type {cpu:#x} is not {arch}")
    if filetype != MH_EXECUTE:
        fail(binary, f"file type {filetype} is not an executable")
    dylibs: list[str] = []
    found_minos = None
    signature = None
    symtab = None
    offset = 32
    for _ in range(ncmds):
        cmd, cmdsize = struct.unpack_from("<II", data, offset)
        kind = cmd & ~LC_REQ_DYLD
        if kind == LC_LOAD_DYLIB:
            (name_off,) = struct.unpack_from("<I", data, offset + 8)
            dylibs.append(cstring(data, offset + name_off))
        elif kind == LC_BUILD_VERSION:
            platform, version = struct.unpack_from("<II", data, offset + 8)
            if platform != PLATFORM_MACOS:
                fail(binary, f"platform {platform} is not macOS")
            found_minos = f"{version >> 16}.{(version >> 8) & 0xFF}"
        elif kind == LC_CODE_SIGNATURE:
            signature = struct.unpack_from("<II", data, offset + 8)
        elif kind == LC_SYMTAB:
            symtab = struct.unpack_from("<IIII", data, offset + 8)
        offset += cmdsize
    if found_minos != minos:
        fail(binary, f"minimum macOS is {found_minos}, expected {minos}")
    allowed = {LIBSYSTEM, *stubs}
    unexpected = [d for d in dylibs if d not in allowed]
    if unexpected or LIBSYSTEM not in dylibs:
        fail(binary, f"loads {dylibs}; allowed are {sorted(allowed)}")
    if symtab is None:
        fail(binary, "no symbol table")
    symoff, nsyms, stroff, _strsize = symtab
    imported: dict[str, set[str]] = {d: set() for d in dylibs}
    for i in range(nsyms):
        strx, ntype, _sect, desc, _value = struct.unpack_from(
            "<IBBhQ", data, symoff + 16 * i
        )
        if ntype & N_TYPE != N_UNDF or not ntype & N_EXT:
            continue
        ordinal = (desc >> 8) & 0xFF
        name = cstring(data, stroff + strx)
        if not 1 <= ordinal <= len(dylibs):
            fail(binary, f"{name} has library ordinal {ordinal}")
        imported[dylibs[ordinal - 1]].add(name)
    for lib, used in imported.items():
        missing = used - stubs.get(lib, used)
        if missing:
            fail(binary, f"{lib}: the stub misses {sorted(missing)}")
    if signature is not None:
        verify_signature(binary, data, *signature)
    elif arch == "arm64":
        fail(binary, "no code signature, which arm64 macOS requires")
    return imported


def verify_signature(binary: Path, data: bytes, dataoff: int, datasize: int) -> None:
    blob = data[dataoff : dataoff + datasize]
    magic, _length, count = struct.unpack_from(">III", blob, 0)
    if magic != CSMAGIC_EMBEDDED_SIGNATURE:
        fail(binary, "the code signature is not an embedded signature")
    directory = None
    for i in range(count):
        _type, off = struct.unpack_from(">II", blob, 12 + 8 * i)
        if struct.unpack_from(">I", blob, off)[0] == CSMAGIC_CODEDIRECTORY:
            directory = off
    if directory is None:
        fail(binary, "the code signature has no code directory")
    cd = blob[directory:]
    (
        _magic,
        _length,
        _version,
        flags,
        hash_offset,
        _ident,
        _special,
        code_slots,
        code_limit,
        hash_size,
        hash_type,
        _platform,
        page_shift,
    ) = struct.unpack_from(">IIIIIIIIIBBBB", cd, 0)
    if not flags & CS_ADHOC:
        fail(binary, "the code signature is not ad hoc")
    if hash_type != CS_HASHTYPE_SHA256 or hash_size != 32:
        fail(binary, f"hash type {hash_type} is not SHA-256")
    if code_limit != dataoff:
        fail(
            binary, f"signature covers {code_limit} bytes, not the {dataoff} before it"
        )
    page = 1 << page_shift
    if code_slots != (code_limit + page - 1) // page:
        fail(binary, "the code directory has the wrong number of pages")
    for i in range(code_slots):
        want = cd[hash_offset + 32 * i : hash_offset + 32 * (i + 1)]
        got = hashlib.sha256(data[i * page : min((i + 1) * page, code_limit)]).digest()
        if want != got:
            fail(binary, f"page {i} does not match its signed hash")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--arch", choices=sorted(CPU), required=True)
    parser.add_argument("--minos", required=True)
    parser.add_argument("--stubs", type=Path, required=True)
    parser.add_argument("binaries", type=Path, nargs="+")
    args = parser.parse_args()
    stubs = stub_libraries(args.stubs)
    used: dict[str, set[str]] = {lib: set() for lib in stubs}
    for binary in args.binaries:
        imported = check(binary, args.arch, args.minos, stubs)
        for lib, symbols in imported.items():
            used.setdefault(lib, set()).update(symbols)
        summary = "; ".join(
            f"{lib} ({len(s)} symbols)" for lib, s in sorted(imported.items())
        )
        signed = (
            "ad-hoc signed" if args.arch == "arm64" else "signed if at all, validly"
        )
        print(
            f"ok {binary}: {args.arch}, macOS {args.minos}+, {signed}, loads {summary}"
        )
    for lib, listed in stubs.items():
        unused = listed - used[lib]
        if unused:
            raise SystemExit(
                f"{lib}: the stub lists {sorted(unused)}, which no binary uses"
            )
    return 0


if __name__ == "__main__":
    sys.exit(main())
