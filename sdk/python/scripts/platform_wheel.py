"""Turns the pure `borril` wheel into a platform wheel that carries the native binaries.

`borrild` goes into the package as `borril/_bin/borrild`, where the SDK looks for it
before `PATH`. The `borril` command, when given, goes into the wheel's scripts, so an
installer puts it in the environment's `bin` directory. The platform tag is read from
the `borrild` binary itself: an ELF binary linked against glibc gets the manylinux tag of
the newest glibc symbol version it needs, one linked against musl gets musllinux_1_2,
and a Mach-O binary gets the macOS tag of its minimum OS version.

Usage:
    python platform_wheel.py PURE_WHEEL --borrild PATH [--borril PATH] --out DIR
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import re
import struct
import sys
import zipfile
from pathlib import Path

PYPI_FILE_LIMIT = 100 * 1024 * 1024
ZIP_DATE = (1980, 1, 1, 0, 0, 0)
ELF_ARCH = {0x3E: "x86_64", 0xB7: "aarch64"}
MACHO_ARCH = {0x01000007: "x86_64", 0x0100000C: "arm64"}


class WheelError(Exception):
    pass


def elf_tag(data: bytes, allow_unstripped: bool) -> str:
    if data[4] != 2 or data[5] != 1:
        raise WheelError("only 64-bit little-endian ELF binaries are supported")
    machine = struct.unpack_from("<H", data, 18)[0]
    arch = ELF_ARCH.get(machine)
    if arch is None:
        raise WheelError(f"unsupported ELF machine {machine:#x}")
    phoff, shoff = struct.unpack_from("<QQ", data, 32)
    phentsize, phnum, shentsize, shnum = struct.unpack_from("<HHHH", data, 54)
    interp = b""
    for i in range(phnum):
        base = phoff + i * phentsize
        p_type = struct.unpack_from("<I", data, base)[0]
        if p_type == 3:
            offset, _, _, filesz = struct.unpack_from("<QQQQ", data, base + 8)
            interp = data[offset : offset + filesz].rstrip(b"\0")
    for i in range(shnum):
        sh_type = struct.unpack_from("<I", data, shoff + i * shentsize + 4)[0]
        if sh_type == 2 and not allow_unstripped:
            raise WheelError("the binary has a symbol table; strip it first")
    if b"ld-musl" in interp:
        return f"musllinux_1_2_{arch}"
    if b"ld-linux" not in interp:
        raise WheelError(f"unknown ELF interpreter {interp!r}; expected glibc or musl")
    minors = [int(m) for m in re.findall(rb"GLIBC_2\.(\d+)", data)]
    return f"manylinux_2_{max(minors, default=17)}_{arch}"


def macho_tag(data: bytes) -> str:
    cputype, _, _, ncmds = struct.unpack_from("<iIII", data, 4)
    arch = MACHO_ARCH.get(cputype & 0xFFFFFFFF)
    if arch is None:
        raise WheelError(f"unsupported Mach-O CPU type {cputype:#x}")
    offset = 32
    minos = None
    for _ in range(ncmds):
        cmd, size = struct.unpack_from("<II", data, offset)
        if cmd == 0x32:
            minos = struct.unpack_from("<I", data, offset + 12)[0]
        elif cmd == 0x24:
            minos = struct.unpack_from("<I", data, offset + 8)[0]
        offset += size
    if minos is None:
        raise WheelError("the Mach-O binary names no minimum macOS version")
    major, minor = minos >> 16, (minos >> 8) & 0xFF
    return f"macosx_{major}_{minor if major < 11 else 0}_{arch}"


def platform_tag(binary: Path, allow_unstripped: bool) -> str:
    data = binary.read_bytes()
    if data[:4] == b"\x7fELF":
        return elf_tag(data, allow_unstripped)
    if data[:4] == b"\xcf\xfa\xed\xfe":
        return macho_tag(data)
    raise WheelError(f"{binary} is not a 64-bit ELF or Mach-O executable")


def record_line(name: str, payload: bytes) -> str:
    digest = base64.urlsafe_b64encode(hashlib.sha256(payload).digest()).rstrip(b"=")
    return f"{name},sha256={digest.decode()},{len(payload)}"


def build(
    pure: Path,
    borrild: Path,
    borril: Path | None,
    out: Path,
    allow_unstripped: bool,
) -> Path:
    tag = platform_tag(borrild, allow_unstripped)
    if borril is not None and platform_tag(borril, allow_unstripped) != tag:
        raise WheelError("borril and borrild are built for different platforms")
    match = re.fullmatch(r"borril-([^-]+)-py3-none-any\.whl", pure.name)
    if match is None:
        raise WheelError(f"{pure.name} is not a pure borril wheel")
    version = match.group(1)
    dist_info = f"borril-{version}.dist-info"
    files: list[tuple[str, bytes, int]] = []
    with zipfile.ZipFile(pure) as src:
        for info in src.infolist():
            if info.is_dir() or info.filename == f"{dist_info}/RECORD":
                continue
            payload = src.read(info)
            if info.filename == f"{dist_info}/WHEEL":
                lines = [
                    line
                    for line in payload.decode().splitlines()
                    if not line.startswith(("Tag:", "Root-Is-Purelib:"))
                ]
                lines += ["Root-Is-Purelib: false", f"Tag: py3-none-{tag}"]
                payload = ("\n".join(lines) + "\n").encode()
            files.append((info.filename, payload, 0o644))
    files.append(("borril/_bin/borrild", borrild.read_bytes(), 0o755))
    if borril is not None:
        files.append(
            (f"borril-{version}.data/scripts/borril", borril.read_bytes(), 0o755)
        )
    record = [record_line(name, payload) for name, payload, _ in files]
    record.append(f"{dist_info}/RECORD,,")
    files.append((f"{dist_info}/RECORD", ("\n".join(record) + "\n").encode(), 0o644))
    out.mkdir(parents=True, exist_ok=True)
    target = out / f"borril-{version}-py3-none-{tag}.whl"
    with zipfile.ZipFile(target, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as dst:
        for name, payload, mode in files:
            info = zipfile.ZipInfo(name, ZIP_DATE)
            info.external_attr = (0o100000 | mode) << 16
            info.compress_type = zipfile.ZIP_DEFLATED
            dst.writestr(info, payload)
    size = target.stat().st_size
    if size >= PYPI_FILE_LIMIT:
        target.unlink()
        raise WheelError(f"the wheel is {size} bytes, over PyPI's 100 MiB file limit")
    return target


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("pure", type=Path, help="the borril-VERSION-py3-none-any wheel")
    parser.add_argument("--borrild", type=Path, required=True)
    parser.add_argument("--borril", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument(
        "--allow-unstripped",
        action="store_true",
        help="accept binaries with a symbol table, such as debug builds for tests",
    )
    args = parser.parse_args(argv)
    try:
        wheel = build(
            args.pure, args.borrild, args.borril, args.out, args.allow_unstripped
        )
    except WheelError as exc:
        print(f"platform_wheel: {exc}", file=sys.stderr)
        return 1
    print(wheel)
    return 0


if __name__ == "__main__":
    sys.exit(main())
