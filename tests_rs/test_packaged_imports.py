import sys
from unittest.mock import Mock


def test_rs_file_types_without_legacy_backend(monkeypatch):
    monkeypatch.setitem(sys.modules, "app.install", None)
    monkeypatch.setitem(sys.modules, "app.models.pack", None)

    from app.models.file_type import FileType
    from app.rs_bridge.feature_service import RsFeatureService

    features = RsFeatureService(Mock(), Mock(), Mock(), Mock(), Mock())

    assert features.fileTypes() == [
        FileType((".torrent",), "BitTorrent 种子文件", "application/x-bittorrent", "torrent"),
    ]
