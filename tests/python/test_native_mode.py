# tests/python/test_native_mode.py
#
# Native-mode tests: exercise the adapter code paths that run when the
# `_virthub` extension is available, using a FAKE native module injected
# into sys.modules. (The shared conftest forces the in-memory stub for the
# other suites.)
#
# State hygiene: these tests re-import virthub.vllm / virthub.lmcache with
# different `_virthub` fakes; a teardown fixture restores the stub mode so
# later suites see the normal in-memory stubs again.

import asyncio
import enum
import importlib
import sys
import types
from types import SimpleNamespace

import pytest


def _install_fake_virthub():
    m = types.ModuleType("_virthub")

    class KvBlockKey:
        def __init__(self, namespace_id, block_id):
            self.namespace_id = namespace_id
            self.block_id = block_id

    class StorageTier(enum.Enum):
        Dram = "Dram"
        Ssd = "Ssd"
        Vram = "Vram"

    m.KvBlockKey = KvBlockKey
    m.StorageTier = StorageTier
    sys.modules["_virthub"] = m
    return m


@pytest.fixture(autouse=True)
def _restore_stub_mode():
    yield
    # Restore stub mode and drop the cached adapter modules so subsequent
    # suites re-import them against the in-memory stubs.
    sys.modules["_virthub"] = None
    sys.modules.pop("virthub.vllm", None)
    sys.modules.pop("virthub.lmcache", None)


def test_detect_default_connector_falls_back_to_v1(monkeypatch):
    import importlib as il

    real_import = il.import_module

    def raise_for_v1_engine(name, *args, **kwargs):
        if name == "vllm.v1.engine":
            raise ImportError("no vLLM V1 engine")
        return real_import(name, *args, **kwargs)

    monkeypatch.setattr(il, "import_module", raise_for_v1_engine)
    monkeypatch.delenv("VIRTHUB_VLLM_CONNECTOR_VERSION", raising=False)
    sys.modules.pop("virthub.vllm", None)
    import virthub.vllm as vllm

    assert vllm.VirthubKVConnector is vllm.VirthubKVConnectorV1


def test_detect_default_connector_prefers_v2(monkeypatch):
    import importlib as il

    real_import = il.import_module

    def ok_for_v1_engine(name, *args, **kwargs):
        if name == "vllm.v1.engine":
            return object()
        return real_import(name, *args, **kwargs)

    monkeypatch.setattr(il, "import_module", ok_for_v1_engine)
    # Another test module sets VIRTHUB_VLLM_CONNECTOR_VERSION at import time,
    # which would short-circuit the detection; clear it for this test.
    monkeypatch.delenv("VIRTHUB_VLLM_CONNECTOR_VERSION", raising=False)
    sys.modules.pop("virthub.vllm", None)
    import virthub.vllm as vllm

    assert vllm.VirthubKVConnector is vllm.VirthubKVConnectorV2


def test_lmcache_tier_mapping_and_native_put():
    m = _install_fake_virthub()
    captured = {}

    class FakeLmClient:
        def __init__(self, config_path):
            captured["config_path"] = config_path

        def put_chunk(self, key, tier, gpu, payload, vaddr, length):
            captured["tier"] = tier
            captured["payload"] = payload
            return SimpleNamespace(
                vaddr=vaddr, size_bytes=length, gpu_device_id=gpu, rkey=7, lkey=7
            )

    m.VirthubLmCacheConnector = FakeLmClient
    sys.modules.pop("virthub.lmcache", None)
    import virthub.lmcache as lm

    connector = lm.VirthubLmCacheConnector({"data_bind_addr": "127.0.0.1:19001"})
    key = lm.KvBlockKey(1, 500)

    meta = asyncio.run(connector.put_chunk(key, "Dram", 0, b"hello", 0x1000, 5))
    assert captured["tier"] is m.StorageTier.Dram, "string tier must map to the enum"
    assert captured["payload"] == b"hello"
    assert meta["rkey"] == 7 and meta["vaddr"] == 0x1000

    # Unknown tier strings fall back to Dram.
    asyncio.run(connector.put_chunk(key, "Bogus", 0, b"x", 0x1000, 1))
    assert captured["tier"] is m.StorageTier.Dram, "unknown tier must fall back to Dram"


def test_vllm_save_kv_layer_normalizes_native_meta():
    m = _install_fake_virthub()

    class FakeVllmClient:
        def __init__(self, config_path):
            pass

        def register_kv_block(self, **kw):
            return SimpleNamespace(
                block_id=kw["block_id"],
                vaddr=kw["vaddr"],
                size_bytes=kw["size"],
                gpu_device_id=kw["gpu_device_id"],
                rkey=11,
                lkey=11,
            )

    m.VirthubVllmConnector = FakeVllmClient
    sys.modules.pop("virthub.vllm", None)
    import virthub.vllm as vllm

    conn = vllm.VirthubKVConnectorV1({"data_bind_addr": "127.0.0.1:19001"})

    class Block:
        block_id = 42
        gpu_ptr = 0x5000
        size = 4096

    class Worker:
        device_id = 0

    conn.save_kv_layer(0, [Block()], Worker())
    entry = conn.block_map[42]
    assert entry["vaddr"] == 0x5000
    assert entry["rkey"] == 11
    assert entry["metadata"] == b""
