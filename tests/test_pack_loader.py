from __future__ import annotations

import asyncio
import base64
import io
import json
import shutil
import zipfile
from pathlib import Path

import pytest

from app.config.cfg import cfg
from app.config.paths import APP_DATA_DIR
from app.loader import findPacks
from app.models.task import RemoteFile, TaskOptions
from tests.helpers import buildRangeHandler


CORE = {"http", "github", "huggingface"}


@pytest.fixture(scope="module")
def desktopPacks(tmp_path_factory):
    folder = tmp_path_factory.mktemp("features")
    for manifest in (Path(__file__).parents[1] / "features").glob("*/manifest.toml"):
        if manifest.parent.name != "jack_yao":
            shutil.copytree(manifest.parent, folder / manifest.parent.name,
                            ignore=shutil.ignore_patterns("__pycache__"))
    return folder


def packIds(features):
    return {pack.packId for pack in features.packs}


async def test_match_ordinary_links_keeps_three_packs(startEngine, desktopPacks):
    features = startEngine(featuresDir=desktopPacks).featureService
    assert packIds(features) == CORE
    assert features.hasFileTypes()
    assert features.match("https://example.org/test.bin")
    assert features.matchPassive("https://github.com/example/project/releases/download/v1/test.zip")
    assert features.matchPassive("https://huggingface.co/org/repo/resolve/main/model.bin")
    assert not features.matchPassive("https://example.org/page")
    assert not features.matchPassive("https://api.bilibili.com/x/web-interface/view")
    assert not features.matchPassive("https://[bad")
    task = await features.parse(TaskOptions(
        url="https://example.org/raw", file=RemoteFile("file.bin", 42, True),
    ))
    assert task.packId == "http"
    assert packIds(features) == CORE


@pytest.mark.parametrize(("url", "extra"), [
    ("ftp://example.org/file", {"ftp"}),
    ("ed2k://|file|hello.bin|4|00000000000000000000000000000000|/", {"ed2k"}),
    ("a" * 40, {"bt"}),
    ("1706.03762", {"arxiv"}),
    ("thunder://QUFhWlo=", {"wrapped_link"}),
    ("https://b23.tv/example", {"ffmpeg", "bili"}),
    ("https://youtu.be/example", {"ffmpeg", "ytdlp"}),
    ("https://example.org/live.m3u8", {"ffmpeg", "m3u8"}),
    ("https://example.org/v2/playlist/01/playlist.json", {"ffmpeg", "m3u8"}),
    ("https://www.huggingface.co:443/papers/1706.03762", {"arxiv"}),
    ("https://arxiv.org/pdf/1706.03762", {"arxiv"}),
])
async def test_match_loads_only_required_dependencies(startEngine, desktopPacks, url, extra):
    features = startEngine(featuresDir=desktopPacks).featureService
    if url.startswith("https:"):
        assert features.matchPassive(url)
    else:
        assert features.match(url)
    assert packIds(features) == CORE | extra


async def test_save_keeps_unloaded_settings(startEngine, desktopPacks):
    configFile = APP_DATA_DIR / "UserConfig.json"
    settings = json.loads(configFile.read_text(encoding="utf-8"))
    settings["Arxiv"] = {"Enabled": False, "FutureOption": 42}
    configFile.write_text(json.dumps(settings), encoding="utf-8")
    cfg.load(configFile)
    features = startEngine(featuresDir=desktopPacks).featureService
    cfg.set(cfg.isClipboardListenerEnabled, not cfg.isClipboardListenerEnabled.value)
    assert json.loads(configFile.read_text(encoding="utf-8"))["Arxiv"]["FutureOption"] == 42
    assert not features.match("1706.03762")
    assert not features.packById("arxiv").config.isEnabled.value


async def test_resume_restores_cross_pack_steps_and_preserves_missing_tasks(startEngine, desktopPacks):
    path = APP_DATA_DIR / "tasks.jsonl"
    task = {
        "taskId": "one", "name": "source", "url": "https://example.org/file", "packId": "github",
        "status": "PAUSED", "steps": [
            {"type": "FtpStep", "stepIndex": 1, "fileIndex": 1, "remotePath": "/remote", "status": "PAUSED"},
            {"type": "zip_pack.task.ZipExtractStep", "stepIndex": 2, "status": "PAUSED"},
        ],
    }
    missing = dict(task, taskId="two", type="absent.task.TaskWithMetadata", opaque={"keep": 123})
    invalid = dict(task, taskId="three", status="UNKNOWN")
    path.write_text("".join(json.dumps(t) + "\n" for t in (task, missing, invalid)), encoding="utf-8")
    engine = startEngine(featuresDir=desktopPacks)
    restored = engine.taskService.taskById("one")
    assert restored.steps[0].remotePath == "/remote"
    assert packIds(engine.featureService) == CORE | {"ftp", "zip"}
    engine.taskService.flush()
    saved = {r["taskId"]: r for line in path.read_text(encoding="utf-8").splitlines() if (r := json.loads(line))}
    assert saved["one"]["steps"][0]["remotePath"] == "/remote"
    assert saved["two"] == missing
    assert saved["three"] == invalid


async def test_ignored_clipboard_links_do_not_load_or_fall_back(startEngine, desktopPacks):
    features = startEngine(featuresDir=desktopPacks, settings={"clipboardIgnoredPacks": ["bili", "ftp"]}).featureService
    assert not features.matchPassive("ftp://example.org/file.zip")
    assert not features.matchPassive("https://b23.tv/example")
    assert packIds(features) == CORE
    assert features.match("ftp://example.org/file.zip")
    assert packIds(features) == CORE | {"ftp"}
    assert not features.matchPassive("https://b23.tv/test.zip")
    cfg.set(cfg.clipboardIgnoredPacks, [])


async def test_disabled_parser_allows_http_fallback_before_and_after_import(startEngine, desktopPacks):
    path = APP_DATA_DIR / "UserConfig.json"
    data = json.loads(path.read_text(encoding="utf-8"))
    data["Arxiv"] = {"Enabled": False}
    path.write_text(json.dumps(data), encoding="utf-8")
    cfg.load(path)
    features = startEngine(featuresDir=desktopPacks, settings={"clipboardIgnoredPacks": ["arxiv"]}).featureService
    url = "https://arxiv.org/pdf/1706.03762.pdf"
    assert features.matchPassive(url)
    assert features.matchPassive(url)
    cfg.set(cfg.clipboardIgnoredPacks, [])


async def test_pack_metadata_does_not_require_imports(startEngine, desktopPacks):
    features = startEngine(featuresDir=desktopPacks).featureService
    clipboard = features.clipboardSources()
    unsupported = set(features.incompatiblePacks({"http"}))
    assert unsupported == {"bt", "ftp", "ed2k"}
    assert packIds(features) == CORE
    features.loadSettings()
    assert features.clipboardSources() == clipboard
    assert set(features.incompatiblePacks({"http"})) == unsupported
    assert not features.hasPendingPacks()
    for pack in features.packs:
        route = pack.manifest.route
        if not route:
            assert pack.packId in CORE
            continue
        assert route.packId == pack.packId
        assert route.fileImport == bool(pack.fileTypes())
        assert route.uriAssociation == bool(pack.uriSchemes())
        assert route.hasRuntimes == bool(pack.runtimes())
        assert set(route.proxySchemes) == (pack.proxySchemes or set())


async def test_import_and_association_load_only_relevant_packs(startEngine, desktopPacks):
    features = startEngine(featuresDir=desktopPacks).featureService
    assert features.fileTypes()
    assert packIds(features) == CORE | {"bt", "m3u8", "ffmpeg"}
    features.loadAssociations()
    assert packIds(features) == CORE | {"bt", "m3u8", "ffmpeg", "ftp", "ed2k", "wrapped_link"}


async def test_parser_priority_ties_keep_discovery_order(startEngine, desktopPacks):
    features = startEngine(featuresDir=desktopPacks).featureService
    assert features.matchPassive("https://example.org/live.m3u8")
    assert features.match("1706.03762")
    assert features.match("a" * 40)
    parsers = features._parsers
    assert [p.pack.packId for p in parsers if p.priority == 80] == ["arxiv", "m3u8"]
    assert [p.pack.packId for p in parsers if p.priority == 85] == ["bt", "huggingface"]


async def test_invalid_setting_does_not_disable_the_pack(startEngine, desktopPacks):
    features = startEngine(featuresDir=desktopPacks).featureService
    path = APP_DATA_DIR / "UserConfig.json"
    data = json.loads(path.read_text(encoding="utf-8"))
    data["BitTorrent"] = {"ConnectionsLimit": "bad", "ListenPort": 12345}
    path.write_text(json.dumps(data), encoding="utf-8")
    assert features.match("a" * 40)
    config = features.packById("bt").config
    assert config.listenPort.value == 12345
    assert isinstance(config.maxConnections.value, int)


def test_same_version_seed_supplies_routes_without_replacing_user_files(desktopPacks, tmp_path):
    target = tmp_path / "features"
    folder = target / "ftp_pack"
    shutil.copytree(desktopPacks / folder.name, folder)
    path = folder / "manifest.toml"
    original = path.read_text(encoding="utf-8").split("[onDemand]")[0]
    path.write_text(original, encoding="utf-8")
    [pack] = findPacks(target, desktopPacks)
    assert pack.route.packId == "ftp"
    assert path.read_text(encoding="utf-8") == original
    path.write_text(original.replace(pack.version, "9.9.9"), encoding="utf-8")
    [changed] = findPacks(target, desktopPacks)
    assert changed.route is None


async def test_invalid_archive_probe_falls_back_to_http(startEngine, desktopPacks, startServer):
    base = await startServer(buildRangeHandler(b"not a zip archive"))
    features = startEngine(featuresDir=desktopPacks).featureService
    task = await features.parse(TaskOptions(url=f"{base}/invalid.zip"))
    assert task.packId == "http"
    assert packIds(features) == CORE | {"zip"}


@pytest.mark.parametrize("platform", ["desktop", "android"])
async def test_parse_concurrent_wrapped_links_after_http_probe(startEngine, desktopPacks, startServer, platform):
    content = io.BytesIO()
    with zipfile.ZipFile(content, "w") as archive:
        archive.writestr("readme.txt", b"test")
    base = await startServer(buildRangeHandler(content.getvalue()))
    link = base64.b64encode(f"AA{base}/archive.zipZZ".encode()).decode()
    engine = startEngine(platform, featuresDir=desktopPacks)
    features = engine.featureService
    loop = asyncio.get_running_loop()
    requests = [loop.create_future() for _ in range(8)]
    for request in requests:
        engine.coroutineRunner.submit(
            features.parse(TaskOptions(url=f"thunder://{link}")),
            done=request.set_result, failed=request.set_exception,
        )
    tasks = await asyncio.wait_for(asyncio.gather(*requests), 15)
    assert all(task.packId == "zip" for task in tasks)
    assert packIds(features) == CORE | {"wrapped_link", "zip"}
    assert len(features.packs) == len(packIds(features))
