from collections.abc import Generator

import jwt
import pytest
from fastapi.testclient import TestClient
from sqlmodel import Session, SQLModel, create_engine
from sqlmodel.pool import StaticPool

from app import crud
from app.api.deps import get_db
from app.core.config import settings
from app.core.security import ALGORITHM, get_password_hash, verify_password
from app.main import app
from app.models import UserCreate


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
def auth_client(
    sqlite_session: Session,
) -> Generator[tuple[TestClient, Session], None, None]:
    def override_get_db() -> Generator[Session, None, None]:
        yield sqlite_session

    previous = dict(app.dependency_overrides)
    app.dependency_overrides[get_db] = override_get_db
    try:
        with TestClient(app) as client:
            yield client, sqlite_session
    finally:
        app.dependency_overrides.clear()
        app.dependency_overrides.update(previous)


def test_verify_password_accepts_matching_secret() -> None:
    hashed = get_password_hash("correct-horse-battery-staple")
    assert verify_password("correct-horse-battery-staple", hashed) is True


def test_verify_password_rejects_wrong_secret() -> None:
    hashed = get_password_hash("correct-horse-battery-staple")
    assert verify_password("wrong-password", hashed) is False
    assert verify_password("", hashed) is False


def test_crud_authenticate_enforces_password(sqlite_session: Session) -> None:
    user = crud.create_user(
        session=sqlite_session,
        user_create=UserCreate(
            email="alice@example.com", password="real-password-123"
        ),
    )
    authenticated = crud.authenticate(
        session=sqlite_session,
        email="alice@example.com",
        password="real-password-123",
    )
    assert authenticated is not None
    assert authenticated.id == user.id

    rejected = crud.authenticate(
        session=sqlite_session,
        email="alice@example.com",
        password="not-the-password",
    )
    assert rejected is None


def test_login_access_token_rejects_incorrect_password(
    auth_client: tuple[TestClient, Session],
) -> None:
    client, session = auth_client
    crud.create_user(
        session=session,
        user_create=UserCreate(
            email="login-user@example.com",
            password="valid-login-secret",
            is_active=True,
        ),
    )
    ok_resp = client.post(
        f"{settings.API_V1_STR}/login/access-token",
        data={"username": "login-user@example.com", "password": "valid-login-secret"},
    )
    assert ok_resp.status_code == 200
    token = ok_resp.json()["access_token"]
    payload = jwt.decode(token, settings.SECRET_KEY, algorithms=[ALGORITHM])
    assert "sub" in payload

    bad_resp = client.post(
        f"{settings.API_V1_STR}/login/access-token",
        data={"username": "login-user@example.com", "password": "incorrect"},
    )
    assert bad_resp.status_code == 400
