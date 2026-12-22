// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "WalletMobileKit",
    platforms: [
        .iOS(.v15),
        .macOS(.v13),
    ],
    products: [
        .library(
            name: "WalletCoreBindings",
            targets: ["WalletCoreBindings"]
        ),
        .executable(
            name: "WalletApp",
            targets: ["WalletApp"]
        ),
    ],
    targets: [
        .systemLibrary(
            name: "wallet_coreFFI",
            path: "generated"
        ),
        .target(
            name: "WalletCoreBindings",
            dependencies: ["wallet_coreFFI"],
            path: "generated",
            sources: ["wallet_core.swift"]
        ),
        .executableTarget(
            name: "WalletApp",
            dependencies: ["WalletCoreBindings"],
            path: "Sources/WalletApp"
        ),
    ]
)
