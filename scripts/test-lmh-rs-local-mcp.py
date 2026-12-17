#!/usr/bin/env python3
from __future__ import annotations

import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("lmh-rs-local-mcp.py")
spec = importlib.util.spec_from_file_location("lmh_rs_local_mcp", SCRIPT)
module = importlib.util.module_from_spec(spec)
assert spec.loader is not None
spec.loader.exec_module(module)


class LocalLauncherTests(unittest.TestCase):
    def test_legacy_config_args_only_include_existing_files(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.assertEqual(module._legacy_config_args(root), [])
            (root / ".local").mkdir()
            (root / ".local" / "wechat.json").write_text("{}", encoding="utf-8")
            (root / ".local" / "qq-local.json").write_text("{}", encoding="utf-8")
            (root / "integrations" / "wecom" / ".local").mkdir(parents=True)
            (root / "integrations" / "wecom" / ".local" / "wecom.json").write_text("{}", encoding="utf-8")
            args = module._legacy_config_args(root)
            self.assertEqual(
                args,
                [
                    "--wechat-config", str(root / ".local" / "wechat.json"),
                    "--qq-config", str(root / ".local" / "qq-local.json"),
                    "--wecom-config", str(root / "integrations" / "wecom" / ".local" / "wecom.json"),
                ],
            )

    def test_wechat_env_payload_only_accepts_valid_key_and_xor(self) -> None:
        payload = json.dumps({"key": "0123456789abcdef", "xor": 136}).encode("utf-8")
        self.assertEqual(
            module._wechat_env_from_payload(payload),
            {"LMH_WECHAT_IMAGE_KEY": "0123456789abcdef", "LMH_WECHAT_IMAGE_XOR": "136"},
        )
        self.assertEqual(
            module._wechat_env_from_payload(b'{"key":"short","xor":300}'), {}
        )
        self.assertEqual(
            module._wechat_env_from_payload(b'{"key":"0123456789abcdef","xor":"0x88"}'),
            {"LMH_WECHAT_IMAGE_KEY": "0123456789abcdef", "LMH_WECHAT_IMAGE_XOR": "136"},
        )
        self.assertEqual(module._wechat_env_from_payload(b"not-json"), {})

    def test_missing_protected_payload_is_skipped(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            self.assertEqual(
                module._load_wechat_secret_env(Path(directory) / "missing.dpapi"), {}
            )


if __name__ == "__main__":
    unittest.main()
