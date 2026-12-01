import MerryMacros
import SwiftSyntaxMacroExpansion
import SwiftSyntaxMacros
import SwiftSyntaxMacrosGenericTestSupport
import Testing

private let testMacroSpecs: [String: MacroSpec] = [
    "Schemable": MacroSpec(
        type: SchemableMacro.self,
        conformances: ["Schemable", "Decodable", "Sendable"]
    ),
    "Guide": MacroSpec(type: GuideMacro.self),
]

private func verifyMacroExpansion(
    _ originalSource: String,
    expandedSource: String,
    diagnostics: [DiagnosticSpec] = [],
    fileID: StaticString = #fileID,
    filePath: StaticString = #filePath,
    line: UInt = #line,
    column: UInt = #column
) {
    assertMacroExpansion(
        originalSource,
        expandedSource: expandedSource,
        diagnostics: diagnostics,
        macroSpecs: testMacroSpecs,
        failureHandler: { spec in
            Issue.record(
                Comment(rawValue: spec.message),
                sourceLocation: SourceLocation(
                    fileID: spec.location.fileID,
                    filePath: spec.location.filePath,
                    line: spec.location.line,
                    column: spec.location.column
                )
            )
        },
        fileID: fileID,
        filePath: filePath,
        line: line,
        column: column
    )
}

@Suite("@Schemable & @Guide Macro Expansion")
struct SchemableMacroTests {
    @Test func structExpansionWithGuides() {
        verifyMacroExpansion(
            """
            @Schemable("Weather request")
            public struct WeatherInput {
                @Guide("City name", .minLength(1))
                public let city: String

                @Guide(.range(1...7))
                public let days: Int?

                public var computedLabel: String { city }
            }
            """,
            expandedSource: """
            public struct WeatherInput {
                public let city: String
                public let days: Int?

                public var computedLabel: String { city }

                public static let jsonSchema: JSONSchema = .object(description: "Weather request", [
                    JSONSchema.Property("city", (String).self, description: "City name", constraints: [.minLength(1)]),
                    JSONSchema.Property("days", (Int?).self, constraints: [.range(1 ... 7)])
                    ])
            }

            extension WeatherInput: Schemable, Decodable, Sendable {
            }
            """
        )
    }

    @Test func guideSupportsNonLiteralDescriptionExpression() {
        verifyMacroExpansion(
            """
            @Schemable
            struct Query {
                @Guide(Self.helpText, .minLength(1))
                let text: String
            }
            """,
            expandedSource: """
            struct Query {
                let text: String

                static let jsonSchema: JSONSchema = .object([
                    JSONSchema.Property("text", (String).self, description: Self.helpText, constraints: [.minLength(1)])
                    ])
            }

            extension Query: Schemable, Decodable, Sendable {
            }
            """
        )
    }

    @Test func stringEnumExpansion() {
        verifyMacroExpansion(
            """
            @Schemable("Unit")
            enum TempUnit: String {
                case celsius
                case fahrenheit = "F"
            }
            """,
            expandedSource: """
            enum TempUnit: String {
                case celsius
                case fahrenheit = "F"

                static let jsonSchema: JSONSchema = .string(description: "Unit", enumValues: ["celsius", "F"])
            }

            extension TempUnit: Schemable, Decodable, Sendable {
            }
            """
        )
    }

    @Test func nonStringEnumEmitsDiagnostic() {
        verifyMacroExpansion(
            """
            @Schemable
            enum BadEnum: Int {
                case one = 1
            }
            """,
            expandedSource: """
            enum BadEnum: Int {
                case one = 1
            }
            """,
            diagnostics: [
                DiagnosticSpec(
                    message: "@Schemable enums must have a String raw value (for example, 'enum Unit: String').",
                    line: 2,
                    column: 6
                ),
            ]
        )
    }

    @Test func emptyStringEnumEmitsDiagnostic() {
        verifyMacroExpansion(
            """
            @Schemable
            enum EmptyUnit: String {
            }
            """,
            expandedSource: """
            enum EmptyUnit: String {
            }
            """,
            diagnostics: [
                DiagnosticSpec(
                    message: "@Schemable enums must declare at least one case.",
                    line: 2,
                    column: 6
                ),
            ]
        )
    }

    @Test func customCodingKeysEmitsDiagnostic() {
        verifyMacroExpansion(
            """
            @Schemable
            struct RenamedInput {
                let cityName: String

                enum CodingKeys: String, CodingKey {
                    case cityName = "city_name"
                }
            }
            """,
            expandedSource: """
            struct RenamedInput {
                let cityName: String

                enum CodingKeys: String, CodingKey {
                    case cityName = "city_name"
                }
            }
            """,
            diagnostics: [
                DiagnosticSpec(
                    message: "@Schemable structs cannot define custom CodingKeys; conform to Schemable manually with JSONSchema.object so JSON keys stay in sync.",
                    line: 5,
                    column: 10
                ),
            ]
        )
    }
}
