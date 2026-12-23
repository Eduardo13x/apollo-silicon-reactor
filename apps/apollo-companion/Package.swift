// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "ApolloCompanion",
    platforms: [.macOS(.v13)],
    products: [
        .library(name: "ApolloCompanionCore", targets: ["ApolloCompanionCore"]),
        .executable(name: "ApolloCompanionApp", targets: ["ApolloCompanionApp"])
    ],
    targets: [
        .target(
            name: "ApolloCompanionCore",
            path: "Sources/ApolloCompanionCore"
        ),
        .executableTarget(
            name: "ApolloCompanionApp",
            dependencies: ["ApolloCompanionCore"],
            path: "Sources/ApolloCompanionApp"
        ),
        .testTarget(
            name: "ApolloCompanionCoreTests",
            dependencies: ["ApolloCompanionCore"],
            path: "Tests/ApolloCompanionCoreTests"
        )
    ]
)
