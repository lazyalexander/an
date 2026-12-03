from contextlib import contextmanager
from pathlib import Path
from zipfile import ZipFile

import pytest


@pytest.fixture
def previous_studio(tmp_path):
    # Real detached server, client and runner from 5ca5eb38. Self-contained
    # for shallow checkouts and source distributions without Git history.
    with ZipFile(Path(__file__).with_name("fixtures") / "controller-v1.zip") as fixture:
        fixture.extractall(tmp_path / "previous")
    return tmp_path / "previous/studio"


@pytest.fixture
def isolated_controller(tmp_path, monkeypatch):
    from an_host.client import stop

    @contextmanager
    def scope(*, task=None, workspace=None):
        with monkeypatch.context() as patch:
            patch.setenv("AN_HOME", str(tmp_path / "registry"))
            patch.delenv("AN_TURN", raising=False)
            try:
                yield
            finally:
                stop(task, workspace, "studio")

    return scope
