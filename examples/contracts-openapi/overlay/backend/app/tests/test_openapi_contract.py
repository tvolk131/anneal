"""Offline SQLite FastAPI TestClient & OpenAPI smoke tests.

These tests intentionally assert core backend behavior (OpenAPI schema export
and /api/v1/items/ CRUD on title/id/owner_id) without pinning optional item
fields like `description`. That models a realistic backend test suite that
keeps passing when `description` is renamed, demonstrating why Anneal's
downstream OpenAPI -> TypeScript consumer verification catches API contract
breaks that backend-only tests miss.
"""

from __future__ import annotations

from collections.abc import Generator

import pytest
from fastapi.testclient import TestClient
from sqlmodel import Session, SQLModel, create_engine
from sqlmodel.pool import StaticPool

from app.api.deps import get_current_user, get_db
from app.core.config import settings
from app.main import app
from app.models import User


@pytest.fixture(scope="session", autouse=True)
def db() -> None:
    """Override session-scoped Postgres fixture so this module runs offline."""
    return None


@pytest.fixture
def sqlite_session() -> Generator[Session, None, None]:
    engine = create_engine(
        "sqlite://",
        connect_args={"check_same_thread": False},
        poolclass=StaticPool,
    )
    SQLModel.metadata.create_all(engine)
    with Session(engine) as session:
        yield session


@pytest.fixture
def offline_client(
    sqlite_session: Session,
) -> Generator[TestClient, None, None]:
    user = User(
        email="offline-user@example.com",
        hashed_password="synthetic-hashed-password",
        is_active=True,
        is_superuser=False,
    )
    sqlite_session.add(user)
    sqlite_session.commit()
    sqlite_session.refresh(user)

    def override_get_db() -> Generator[Session, None, None]:
        yield sqlite_session

    def override_get_current_user() -> User:
        return user

    previous_overrides = dict(app.dependency_overrides)
    app.dependency_overrides[get_db] = override_get_db
    app.dependency_overrides[get_current_user] = override_get_current_user
    try:
        with TestClient(app) as client:
            yield client
    finally:
        app.dependency_overrides.clear()
        app.dependency_overrides.update(previous_overrides)


def test_openapi_schema_exports_item_routes() -> None:
    schema = app.openapi()
    assert schema["openapi"].startswith("3.")
    items_path = f"{settings.API_V1_STR}/items/"
    assert items_path in schema["paths"]
    assert "get" in schema["paths"][items_path]
    assert "post" in schema["paths"][items_path]


def test_openapi_schema_exports_item_models() -> None:
    schemas = app.openapi()["components"]["schemas"]
    for name in ("ItemCreate", "ItemPublic", "ItemsPublic", "ItemUpdate"):
        assert name in schemas
    item_public = schemas["ItemPublic"]
    assert "title" in item_public["properties"]
    assert "id" in item_public["properties"]
    assert "owner_id" in item_public["properties"]


def test_items_create_and_read_roundtrip(offline_client: TestClient) -> None:
    base = f"{settings.API_V1_STR}/items"
    created = offline_client.post(f"{base}/", json={"title": "Widget"}).json()
    assert created["title"] == "Widget"
    assert "id" in created
    assert "owner_id" in created

    fetched = offline_client.get(f"{base}/{created['id']}")
    assert fetched.status_code == 200
    assert fetched.json()["title"] == "Widget"


def test_items_list_and_delete(offline_client: TestClient) -> None:
    base = f"{settings.API_V1_STR}/items"
    created = offline_client.post(f"{base}/", json={"title": "Disposable"}).json()

    listed = offline_client.get(f"{base}/")
    assert listed.status_code == 200
    payload = listed.json()
    assert payload["count"] == 1
    assert payload["data"][0]["id"] == created["id"]

    deleted = offline_client.delete(f"{base}/{created['id']}")
    assert deleted.status_code == 200
    assert offline_client.get(f"{base}/").json()["count"] == 0
