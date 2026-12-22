BACKEND_SOURCES = [
    "app/__init__.py",
    "app/alembic/env.py",
    "app/alembic/versions/1a31ce608336_add_cascade_delete_relationships.py",
    "app/alembic/versions/9c0a54914c78_add_max_length_for_string_varchar_.py",
    "app/alembic/versions/d98dd8ec85a3_edit_replace_id_integers_in_all_models_.py",
    "app/alembic/versions/e2412789c190_initialize_models.py",
    "app/api/__init__.py",
    "app/api/deps.py",
    "app/api/main.py",
    "app/api/routes/__init__.py",
    "app/api/routes/items.py",
    "app/api/routes/login.py",
    "app/api/routes/private.py",
    "app/api/routes/users.py",
    "app/api/routes/utils.py",
    "app/backend_pre_start.py",
    "app/core/__init__.py",
    "app/core/config.py",
    "app/core/db.py",
    "app/core/security.py",
    "app/crud.py",
    "app/initial_data.py",
    "app/main.py",
    "app/models.py",
    "app/tests/__init__.py",
    "app/tests/api/__init__.py",
    "app/tests/api/routes/__init__.py",
    "app/tests/api/routes/test_items.py",
    "app/tests/api/routes/test_login.py",
    "app/tests/api/routes/test_private.py",
    "app/tests/api/routes/test_users.py",
    "app/tests/conftest.py",
    "app/tests/crud/__init__.py",
    "app/tests/crud/test_user.py",
    "app/tests/scripts/__init__.py",
    "app/tests/scripts/test_backend_pre_start.py",
    "app/tests/scripts/test_test_pre_start.py",
    "app/tests/test_item_has_description.py",
    "app/tests/utils/__init__.py",
    "app/tests/utils/item.py",
    "app/tests/utils/user.py",
    "app/tests/utils/utils.py",
    "app/tests_pre_start.py",
    "app/utils.py",
]

EMAIL_TEMPLATES = [
    "app/email-templates/src/new_account.mjml",
    "app/email-templates/src/reset_password.mjml",
    "app/email-templates/src/test_email.mjml",
    "app/email-templates/build/new_account.html",
    "app/email-templates/build/reset_password.html",
    "app/email-templates/build/test_email.html",
]

SYNTHETIC_APP_ENV = {
    "ENVIRONMENT": "production",
    "PROJECT_NAME": "Full Stack FastAPI Project",
    "POSTGRES_SERVER": "localhost",
    "POSTGRES_USER": "postgres",
    "POSTGRES_PASSWORD": "synthetic-check-password",
    "POSTGRES_DB": "app",
    "SECRET_KEY": "synthetic-check-secret",
    "FIRST_SUPERUSER": "admin@example.com",
    "FIRST_SUPERUSER_PASSWORD": "synthetic-check-password",
    "PYTHONDONTWRITEBYTECODE": "1",
    "PYTHONHASHSEED": "0",
}

filegroup(
    name = "sources",
    srcs = BACKEND_SOURCES,
)

filegroup(
    name = "email_templates",
    srcs = EMAIL_TEMPLATES,
)

command_test(
    name = "check",
    srcs = ["scripts/check_generated.py"] + BACKEND_SOURCES + EMAIL_TEMPLATES,
    deps = {
        "//spec:py_constants": "app/core/generated_constants.py",
    },
    toolchains = ["python"],
    cmd = "python3 scripts/check_generated.py",
    deterministic = True,
)

genrule(
    name = "openapi",
    srcs = BACKEND_SOURCES + EMAIL_TEMPLATES,
    deps = {
        "//spec:py_constants": "app/core/generated_constants.py",
    },
    outs = ["openapi.json"],
    toolchains = ["fastapi_py"],
    env = SYNTHETIC_APP_ENV,
    cmd = """"$FASTAPI_PYTHON" -c 'import app.main, json; print(json.dumps(app.main.app.openapi()))' > openapi.json""",
    deterministic = True,
)

command_test(
    name = "item_tests",
    srcs = BACKEND_SOURCES + EMAIL_TEMPLATES,
    deps = {
        "//spec:py_constants": "app/core/generated_constants.py",
    },
    toolchains = ["fastapi_py"],
    env = SYNTHETIC_APP_ENV,
    cmd = 'PYTHONPATH=. "$FASTAPI_PYTHON" -m pytest -q -o cache_dir="$TMPDIR/pytest-cache" app/tests/test_item_has_description.py',
    deterministic = True,
)
