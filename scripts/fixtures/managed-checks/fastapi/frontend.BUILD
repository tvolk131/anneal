CONSUMER_SOURCES = [
    "src/utils.ts",
    "src/theme.tsx",
    "src/routes/_layout/items.tsx",
    "src/routes/_layout/admin.tsx",
    "src/components/Admin/AddUser.tsx",
    "src/components/Admin/EditUser.tsx",
]

APP_SOURCES = [
    "src/components/Admin/AddUser.tsx",
    "src/components/Admin/DeleteUser.tsx",
    "src/components/Admin/EditUser.tsx",
    "src/components/Common/ItemActionsMenu.tsx",
    "src/components/Common/Navbar.tsx",
    "src/components/Common/NotFound.tsx",
    "src/components/Common/Sidebar.tsx",
    "src/components/Common/SidebarItems.tsx",
    "src/components/Common/UserActionsMenu.tsx",
    "src/components/Common/UserMenu.tsx",
    "src/components/Items/AddItem.tsx",
    "src/components/Items/DeleteItem.tsx",
    "src/components/Items/EditItem.tsx",
    "src/components/Pending/PendingItems.tsx",
    "src/components/Pending/PendingUsers.tsx",
    "src/components/UserSettings/Appearance.tsx",
    "src/components/UserSettings/ChangePassword.tsx",
    "src/components/UserSettings/DeleteAccount.tsx",
    "src/components/UserSettings/DeleteConfirmation.tsx",
    "src/components/UserSettings/UserInformation.tsx",
    "src/components/ui/button.tsx",
    "src/components/ui/checkbox.tsx",
    "src/components/ui/close-button.tsx",
    "src/components/ui/color-mode.tsx",
    "src/components/ui/dialog.tsx",
    "src/components/ui/drawer.tsx",
    "src/components/ui/field.tsx",
    "src/components/ui/input-group.tsx",
    "src/components/ui/link-button.tsx",
    "src/components/ui/menu.tsx",
    "src/components/ui/pagination.tsx",
    "src/components/ui/password-input.tsx",
    "src/components/ui/provider.tsx",
    "src/components/ui/radio.tsx",
    "src/components/ui/skeleton.tsx",
    "src/components/ui/toaster.tsx",
    "src/hooks/useAuth.ts",
    "src/hooks/useCustomToast.ts",
    "src/main.tsx",
    "src/routeTree.gen.ts",
    "src/routes/__root.tsx",
    "src/routes/_layout.tsx",
    "src/routes/_layout/admin.tsx",
    "src/routes/_layout/index.tsx",
    "src/routes/_layout/items.tsx",
    "src/routes/_layout/settings.tsx",
    "src/routes/login.tsx",
    "src/routes/recover-password.tsx",
    "src/routes/reset-password.tsx",
    "src/routes/signup.tsx",
    "src/theme.tsx",
    "src/theme/button.recipe.ts",
    "src/utils.ts",
    "src/vite-env.d.ts",
]

PUBLIC_ASSETS = [
    "public/assets/images/fastapi-logo.svg",
    "public/assets/images/favicon.png",
]

CONFIG_SOURCES = [
    "package.json",
    "tsconfig.json",
    "tsconfig.build.json",
    "tsconfig.node.json",
    "vite.config.ts",
    "index.html",
]

filegroup(
    name = "consumer_sources",
    srcs = CONSUMER_SOURCES,
)

filegroup(
    name = "app_sources",
    srcs = APP_SOURCES,
)

genrule(
    name = "client",
    srcs = [
        "package.json",
        "openapi-ts.config.ts",
        "biome.json",
    ],
    deps = {
        "//backend:openapi": "openapi.json",
    },
    out_dirs = ["src/client"],
    toolchains = ["node", "fastapi_node_deps"],
    cmd = """set -eu
ln -s "$FASTAPI_NODE_MODULES" node_modules
mkdir -p src/client
./node_modules/.bin/openapi-ts -i openapi.json -o src/client
./node_modules/.bin/biome format --write src/client
""",
    deterministic = True,
)

command_test(
    name = "check",
    srcs = ["scripts/check_generated.mjs"] + CONSUMER_SOURCES,
    deps = {
        "//spec:ts_constants": "src/generatedConstants.ts",
        "//frontend:client": "src/client",
    },
    toolchains = ["node"],
    cmd = "node scripts/check_generated.mjs",
    deterministic = True,
)

command_test(
    name = "typecheck",
    srcs = CONFIG_SOURCES + APP_SOURCES,
    deps = {
        "//spec:ts_constants": "src/generatedConstants.ts",
        "//frontend:client": "src/client",
    },
    toolchains = ["node", "fastapi_node_deps"],
    cmd = """set -eu
ln -s "$FASTAPI_NODE_MODULES" node_modules
./node_modules/.bin/tsc -p tsconfig.build.json
""",
    deterministic = True,
)

command_test(
    name = "items_table_test",
    srcs = ["scripts/test_items_table.mjs"] + CONFIG_SOURCES + APP_SOURCES,
    deps = {
        "//spec:ts_constants": "src/generatedConstants.ts",
        "//frontend:client": "src/client",
    },
    toolchains = ["node", "fastapi_node_deps"],
    cmd = """set -eu
ln -s "$FASTAPI_NODE_MODULES" node_modules
node --test scripts/test_items_table.mjs
""",
    deterministic = True,
)

genrule(
    name = "build",
    srcs = CONFIG_SOURCES + APP_SOURCES + PUBLIC_ASSETS,
    deps = {
        "//spec:ts_constants": "src/generatedConstants.ts",
        "//frontend:client": "src/client",
    },
    out_dirs = ["dist"],
    toolchains = ["node", "fastapi_node_deps"],
    cmd = """set -eu
ln -s "$FASTAPI_NODE_MODULES" node_modules
./node_modules/.bin/vite build --outDir dist
""",
    deterministic = True,
)
