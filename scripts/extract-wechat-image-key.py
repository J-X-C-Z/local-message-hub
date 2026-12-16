#!/usr/bin/env python3
"""Read-only, non-invasive Weixin 4.x image key auto-extraction.

The legacy extractor followed a version-specific `global_config` pointer
chain, which moved in Weixin 4.2.1.11. This helper instead scans readable
process memory read-only, validates each integer candidate by deriving
MD5(str(cfgDword)+wxid)[:16] and decrypting a real V2 `.dat` sample, then
stores the account-bound AES key (and XOR byte) in current-user DPAPI JSON.
Neither the candidate nor the key is ever printed or passed on a command line.
"""
from __future__ import annotations

import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import sys
import tempfile
from ctypes import wintypes

V2_MAGIC = b"\x07\x08V2\x08\x07"


class _DataBlob(ctypes.Structure):
    _fields_ = [("cbData", wintypes.DWORD), ("pbData", ctypes.POINTER(ctypes.c_byte))]


def _dpapi_protect(data: bytes) -> bytes:
    source_buffer = ctypes.create_string_buffer(data)
    source = _DataBlob(len(data), ctypes.cast(source_buffer, ctypes.POINTER(ctypes.c_byte)))
    output = _DataBlob()
    crypt = ctypes.WinDLL("crypt32", use_last_error=True)
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.LocalFree.argtypes = [ctypes.c_void_p]
    kernel.LocalFree.restype = ctypes.c_void_p
    crypt.CryptProtectData.argtypes = [
        ctypes.POINTER(_DataBlob), wintypes.LPCWSTR, ctypes.POINTER(_DataBlob),
        ctypes.c_void_p, ctypes.c_void_p, wintypes.DWORD, ctypes.POINTER(_DataBlob),
    ]
    crypt.CryptProtectData.restype = wintypes.BOOL
    ok = crypt.CryptProtectData(
        ctypes.byref(source), "Local Message Hub WeChat image key",
        None, None, None, 1, ctypes.byref(output),
    )
    if not ok:
        raise OSError(ctypes.get_last_error(), "DPAPI protect failed")
    try:
        return ctypes.string_at(output.pbData, output.cbData)
    finally:
        kernel.LocalFree(output.pbData)


def _atomic_write(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(prefix=path.name + ".", suffix=".tmp", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    except OSError:
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise


class _MBI(ctypes.Structure):
    _fields_ = [
        ("BaseAddress", ctypes.c_void_p),
        ("AllocationBase", ctypes.c_void_p),
        ("AllocationProtect", wintypes.DWORD),
        ("__a1", wintypes.DWORD),
        ("RegionSize", ctypes.c_size_t),
        ("State", wintypes.DWORD),
        ("Protect", wintypes.DWORD),
        ("Type", wintypes.DWORD),
        ("__a2", wintypes.DWORD),
    ]


_k32 = ctypes.WinDLL("kernel32", use_last_error=True)
_k32.OpenProcess.restype = wintypes.HANDLE
_k32.ReadProcessMemory.argtypes = [
    wintypes.HANDLE, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t,
    ctypes.POINTER(ctypes.c_size_t),
]
_k32.VirtualQueryEx.argtypes = [
    wintypes.HANDLE, ctypes.c_void_p, ctypes.POINTER(_MBI), ctypes.c_size_t,
]
_k32.VirtualQueryEx.restype = ctypes.c_size_t


def _weixin_pids() -> list[int]:
    result = subprocess.run(
        ["tasklist", "/FI", "IMAGENAME eq Weixin.exe", "/FO", "CSV", "/NH"],
        capture_output=True, text=True, encoding="gbk", errors="replace",
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    pids = []
    for line in (result.stdout or "").splitlines():
        parts = line.strip().strip('"').split('","')
        if len(parts) >= 2 and parts[1].isdigit():
            pids.append(int(parts[1]))
    return pids


def _v2_samples(root: Path, limit: int = 8) -> list[bytes]:
    samples: list[bytes] = []
    for directory, _, files in os.walk(root):
        for name in files:
            if not name.lower().endswith(".dat"):
                continue
            path = Path(directory) / name
            try:
                data = path.read_bytes()
            except OSError:
                continue
            if len(data) >= 31 and data[:6] == V2_MAGIC:
                samples.append(data)
                if len(samples) >= limit:
                    return samples
    return samples


def _container_first_blocks(data: bytes) -> bytes:
    return data[15:min(len(data), 47)]


def _header_ok(plain: bytes) -> bool:
    if len(plain) < 26:
        return False
    if plain[:8] == b"\x89PNG\r\n\x1a\n":
        width, height = struct.unpack_from(">II", plain, 16)
        return (plain[8:12] == b"\x00\x00\x00\r" and plain[12:16] == b"IHDR"
                and 1 <= width <= 20000 and 1 <= height <= 20000
                and plain[24] in (1, 2, 4, 8, 16) and plain[25] in (0, 2, 3, 4, 6))
    if plain[:3] == b"\xff\xd8\xff" and plain[3] in (0xE0, 0xE1, 0xE2, 0xDB, 0xEE, 0xC0):
        return True
    if plain[:2] == b"BM":
        _size, reserved, offset, _dib_size = struct.unpack_from("<IHHI", plain, 2)
        dib = struct.unpack_from("<I", plain, 14)[0]
        return reserved == 0 and 26 <= offset < 1_000_000 and dib in (12, 40, 52, 56, 64, 108, 124)
    return False


def _decrypt(data: bytes, key: bytes, xor: int) -> bytes | None:
    from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
    aes_size, xor_size = struct.unpack_from("<LL", data, 6)
    aligned = aes_size + (16 - aes_size % 16 if aes_size % 16 else 16)
    if 15 + aligned > len(data) or xor_size > len(data) - 15 - aligned:
        return None
    decryptor = Cipher(algorithms.AES(key), modes.ECB()).decryptor()
    plain_aes = decryptor.update(data[15:15 + aligned]) + decryptor.finalize()
    pad = plain_aes[-1] if plain_aes else 0
    if 1 <= pad <= 16 and plain_aes[-pad:] == bytes([pad]) * pad:
        plain_aes = plain_aes[:-pad]
    raw_end = len(data) - xor_size
    out = plain_aes + data[15 + aligned:raw_end] + bytes(b ^ (xor & 0xFF) for b in data[raw_end:])
    if _header_ok(out):
        return out
    return None


def _find_material(pid: int, wxid: str, samples: list[bytes]):
    from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
    handle = _k32.OpenProcess(0x0410, False, pid)
    if not handle:
        return None
    def read(address: int, size: int) -> bytes | None:
        buffer = ctypes.create_string_buffer(size)
        copied = ctypes.c_size_t(0)
        if _k32.ReadProcessMemory(handle, ctypes.c_void_p(address), buffer, size, ctypes.byref(copied)) and copied.value == size:
            return buffer.raw
        return None
    try:
        sample = samples[0]
        ciphertext = _container_first_blocks(sample)
        regions = []
        address = 0
        info = _MBI()
        size = ctypes.sizeof(info)
        while address < 0x7FFFFFFFFFFF:
            if not _k32.VirtualQueryEx(handle, ctypes.c_void_p(address), ctypes.byref(info), size):
                break
            base = info.BaseAddress or 0
            region_size = info.RegionSize or 0
            if not base and not region_size:
                break
            protect = info.Protect & 0xFF
            if (info.State == 0x1000 and protect in (0x04, 0x08, 0x20, 0x40, 0x80)
                    and not (info.Protect & 0x100) and info.Type == 0x20000):
                regions.append((base, region_size))
            address = base + region_size if region_size else address + 0x1000
        regions.sort(key=lambda item: item[1], reverse=True)
        seen: set[int] = set()
        for base, region_size in regions:
            pos = 0
            while pos < region_size:
                blob = read(base + pos, min(4 * 1024 * 1024, region_size - pos))
                if blob and len(blob) >= 4:
                    values = struct.unpack_from("<" + "I" * (len(blob) // 4), blob, 0)
                    for value in values:
                        if value == 0 or value in seen:
                            continue
                        seen.add(value)
                        key = hashlib.md5((str(value) + wxid).encode()).hexdigest()[:16].encode()
                        decryptor = Cipher(algorithms.AES(key), modes.ECB()).decryptor()
                        first = decryptor.update(ciphertext) + decryptor.finalize()
                        if _header_ok(first):
                            xor = value & 0xFF
                            verified = 0
                            for candidate in samples:
                                if _decrypt(candidate, key, xor) is not None:
                                    verified += 1
                            if verified >= min(2, len(samples)):
                                return key, xor, verified
                pos += 4 * 1024 * 1024
        return None
    finally:
        _k32.CloseHandle(handle)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--account", required=True)
    parser.add_argument("--wechat-root", type=Path, default=Path.home() / "Documents" / "xwechat_files")
    parser.add_argument("--rust-root", type=Path, required=True)
    args = parser.parse_args()
    account = args.account.strip()
    wxid = re.sub(r"_\w{4}$", "", account)
    account_dir = args.wechat_root / account
    if not account_dir.is_dir():
        account_dir = args.wechat_root / wxid
    samples = _v2_samples(account_dir)
    if not samples:
        print(json.dumps({"extracted": False, "reason": "no_v2_dat_samples"}))
        return 1
    for pid in _weixin_pids():
        material = _find_material(pid, wxid, samples)
        if material is None:
            continue
        key, xor, verified = material
        payload = json.dumps({
            "version": 1, "account_id": wxid, "key": key.decode("ascii"), "xor": xor,
        }, separators=(",", ":")).encode("utf-8")
        encrypted = _dpapi_protect(payload)
        digest = hashlib.sha256(wxid.encode("utf-8")).hexdigest()
        targets = [
            args.rust_root / ".data" / "secrets" / "wechat-image-key.dpapi",
            args.rust_root / ".data" / "image_keys" / f"{digest}.dpapi",
        ]
        for target in targets:
            _atomic_write(target, encrypted)
        print(json.dumps({
            "extracted": True, "account_id": wxid, "verified_samples": verified,
            "xor_configured": True, "stored_paths": [str(t) for t in targets],
        }))
        return 0
    print(json.dumps({"extracted": False, "reason": "no_validated_cfg_dword_in_weixin_memory"}))
    return 1


if __name__ == "__main__":
    sys.exit(main())
