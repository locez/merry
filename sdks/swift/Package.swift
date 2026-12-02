// swift-tools-version: 6.0
import CompilerPluginSupport
import Foundation
import PackageDescription

let packageDir = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
let environment = ProcessInfo.processInfo.environment

let xcframeworkPath = environment["MERRY_FFI_XCFRAMEWORK_PATH"]
let xcframeworkURL = environment["MERRY_FFI_XCFRAMEWORK_URL"]
let xcframeworkChecksum = environment["MERRY_FFI_XCFRAMEWORK_CHECKSUM"]

let cMerryFFITarget: Target
let merryFFILinkerSettings: [LinkerSetting]

let staticLibLinkerSettings: [LinkerSetting] = [
    .linkedLibrary("sqlite3", .when(platforms: [.iOS, .macCatalyst, .macOS, .visionOS])),
    .linkedFramework("CoreFoundation", .when(platforms: [.iOS, .macCatalyst, .macOS, .visionOS])),
    .linkedFramework("Security", .when(platforms: [.iOS, .macCatalyst, .macOS, .visionOS])),
    .linkedFramework("SystemConfiguration", .when(platforms: [.iOS, .macCatalyst, .macOS, .visionOS])),
    .linkedFramework("AppKit", .when(platforms: [.macOS])),
    .linkedFramework("CoreGraphics", .when(platforms: [.macOS])),
]

if let xcframeworkPath, !xcframeworkPath.isEmpty {
    cMerryFFITarget = .binaryTarget(
        name: "CMerryFFI",
        path: xcframeworkPath
    )
    merryFFILinkerSettings = staticLibLinkerSettings
} else if let xcframeworkURL, !xcframeworkURL.isEmpty,
          let xcframeworkChecksum, !xcframeworkChecksum.isEmpty
{
    cMerryFFITarget = .binaryTarget(
        name: "CMerryFFI",
        url: xcframeworkURL,
        checksum: xcframeworkChecksum
    )
    merryFFILinkerSettings = staticLibLinkerSettings
} else {
    let libDir: String
    if let overrideDir = environment["MERRY_FFI_LIB_DIR"], !overrideDir.isEmpty {
        libDir = overrideDir
    } else {
        libDir = packageDir
            .appendingPathComponent("../../target/debug")
            .standardizedFileURL
            .path
    }
    cMerryFFITarget = .target(
        name: "CMerryFFI",
        path: "Sources/CMerryFFI",
        publicHeadersPath: "include"
    )
    merryFFILinkerSettings = [
        .unsafeFlags([
            "-L\(libDir)",
            "-lmerry_uniffi",
            "-Xlinker", "-rpath", "-Xlinker", libDir,
        ]),
        .linkedLibrary("sqlite3", .when(platforms: [.iOS, .macCatalyst, .macOS, .visionOS])),
    ]
}

let package = Package(
    name: "Merry",
    platforms: [
        .iOS(.v17),
        .macCatalyst(.v17),
        .macOS(.v14),
        .visionOS(.v1),
    ],
    products: [
        .library(
            name: "Merry",
            targets: ["Merry"]
        ),
    ],
    dependencies: [
        .package(url: "https://github.com/swiftlang/swift-syntax.git", "600.0.0"..<"604.0.0"),
    ],
    targets: [
        cMerryFFITarget,
        .target(
            name: "MerryFFI",
            dependencies: ["CMerryFFI"],
            path: "Sources/MerryFFI",
            swiftSettings: [
                .swiftLanguageMode(.v5),
            ],
            linkerSettings: merryFFILinkerSettings
        ),
        .macro(
            name: "MerryMacros",
            dependencies: [
                .product(name: "SwiftDiagnostics", package: "swift-syntax"),
                .product(name: "SwiftSyntax", package: "swift-syntax"),
                .product(name: "SwiftSyntaxBuilder", package: "swift-syntax"),
                .product(name: "SwiftSyntaxMacros", package: "swift-syntax"),
                .product(name: "SwiftCompilerPlugin", package: "swift-syntax"),
            ],
            path: "Sources/MerryMacros",
            swiftSettings: [
                .swiftLanguageMode(.v6),
            ]
        ),
        .target(
            name: "Merry",
            dependencies: [
                "MerryFFI",
                "MerryMacros",
            ],
            path: "Sources/Merry",
            swiftSettings: [
                .swiftLanguageMode(.v6),
            ]
        ),
        .testTarget(
            name: "MerryTests",
            dependencies: ["Merry"],
            path: "Tests/MerryTests",
            swiftSettings: [
                .swiftLanguageMode(.v6),
            ]
        ),
        .testTarget(
            name: "MerryMacrosTests",
            dependencies: [
                "MerryMacros",
                .product(name: "SwiftSyntaxMacros", package: "swift-syntax"),
                .product(name: "SwiftSyntaxMacrosGenericTestSupport", package: "swift-syntax"),
            ],
            path: "Tests/MerryMacrosTests",
            swiftSettings: [
                .swiftLanguageMode(.v6),
            ]
        ),
    ]
)
