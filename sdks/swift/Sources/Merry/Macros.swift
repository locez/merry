/// Synthesizes deterministic [`Schemable`] (`static let jsonSchema`), `Decodable`,
/// and `Sendable` conformances for a struct or `String`-backed enum at compile time.
///
/// Use `@Guide(...)` on stored properties to attach descriptions and JSON Schema
/// constraints:
///
/// ```swift
/// @Schemable("Weather lookup request")
/// struct WeatherInput {
///     @Guide("City name, e.g. Tokyo")
///     let city: String
///
///     @Guide("Temperature unit")
///     let unit: Unit?
///
///     @Schemable
///     enum Unit: String {
///         case celsius, fahrenheit
///     }
/// }
/// ```
@attached(member, names: named(jsonSchema))
@attached(extension, conformances: Schemable, Decodable, Sendable)
public macro Schemable(_ description: String? = nil) = #externalMacro(
    module: "MerryMacros",
    type: "SchemableMacro"
)

/// Attaches a natural-language description and optional [`GuideConstraint`]s to a
/// stored property inside a `@Schemable` struct.
@attached(peer)
public macro Guide(
    _ description: String,
    _ constraints: GuideConstraint...
) = #externalMacro(
    module: "MerryMacros",
    type: "GuideMacro"
)

/// Attaches [`GuideConstraint`]s without a description to a stored property
/// inside a `@Schemable` struct.
@attached(peer)
public macro Guide(
    _ constraints: GuideConstraint...
) = #externalMacro(
    module: "MerryMacros",
    type: "GuideMacro"
)
