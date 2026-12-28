"""Fixtures for tests against a running gateway, started by scripts/sdk-test.sh, which exports
``LV_BASE_URL``, ``LV_MASTER_KEY`` and ``LV_MOCK_URL``."""

import os

import pytest

import llmvega

BASE_URL = os.environ["LV_BASE_URL"]
MASTER = os.environ["LV_MASTER_KEY"]
MOCK_URL = os.environ["LV_MOCK_URL"]


@pytest.fixture
def master():
    with llmvega.Client(base_url=BASE_URL, api_key=MASTER, max_retries=0) as c:
        yield c


@pytest.fixture
def made_key(master):
    """A new key of its own, so each test's files and videos are its own."""
    return master.admin.keys.create(name="sdk-test")


@pytest.fixture
def key(made_key):
    return made_key["key"]


@pytest.fixture
def client(key):
    with llmvega.Client(base_url=BASE_URL, api_key=key, max_retries=0) as c:
        yield c
