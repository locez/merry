import SwiftCompilerPlugin
import SwiftDiagnostics
import SwiftSyntax
import SwiftSyntaxBuilder
import SwiftSyntaxMacros

@main
struct MerryMacrosPlugin: CompilerPlugin {
    let providingMacros: [any Macro.Type] = [
        SchemableMacro.self,
        GuideMacro.self,
    ]
}

/// Marker peer macro inspected by [`SchemableMacro`]; emits no declarations of its own.
public struct GuideMacro: PeerMacro {
    public static func expansion(
        of node: AttributeSyntax,
        providingPeersOf declaration: some DeclSyntaxProtocol,
        in context: some MacroExpansionContext
    ) throws -> [DeclSyntax] {
        []
    }
}

/// Generates `static let jsonSchema: JSONSchema` and missing `Schemable`/`Decodable`/`Sendable`
/// conformances for structs and non-empty `String`-backed enums.
public struct SchemableMacro: MemberMacro, ExtensionMacro {
    public static func expansion(
        of node: AttributeSyntax,
        providingMembersOf declaration: some DeclGroupSyntax,
        conformingTo protocols: [TypeSyntax],
        in context: some MacroExpansionContext
    ) throws -> [DeclSyntax] {
        let accessPrefix = accessLevelPrefix(for: declaration)
        let typeDescription = extractFirstStringArgument(from: node)

        if let structDecl = declaration.as(StructDeclSyntax.self) {
            return try expandStruct(
                structDecl,
                accessPrefix: accessPrefix,
                description: typeDescription,
                in: context
            )
        }

        if let enumDecl = declaration.as(EnumDeclSyntax.self) {
            return try expandEnum(
                enumDecl,
                accessPrefix: accessPrefix,
                description: typeDescription,
                in: context
            )
        }

        context.diagnose(
            Diagnostic(
                node: Syntax(node),
                message: MacroDiagnostic(
                    id: "unsupported_decl",
                    message: "@Schemable can only be applied to a struct or a String-backed enum."
                )
            )
        )
        return []
    }

    public static func expansion(
        of node: AttributeSyntax,
        attachedTo declaration: some DeclGroupSyntax,
        providingExtensionsOf type: some TypeSyntaxProtocol,
        conformingTo protocols: [TypeSyntax],
        in context: some MacroExpansionContext
    ) throws -> [ExtensionDeclSyntax] {
        if let enumDecl = declaration.as(EnumDeclSyntax.self) {
            guard hasStringRawValue(enumDecl), !collectEnumRawValues(enumDecl).isEmpty else {
                return []
            }
        } else if let structDecl = declaration.as(StructDeclSyntax.self) {
            guard findCustomCodingKeys(in: structDecl) == nil else {
                return []
            }
        } else {
            return []
        }
        guard !protocols.isEmpty else {
            return []
        }
        let conformanceList = protocols.map { $0.trimmedDescription }.joined(separator: ", ")
        let ext: DeclSyntax = "extension \(type.trimmed): \(raw: conformanceList) {}"
        guard let extensionDecl = ext.as(ExtensionDeclSyntax.self) else {
            return []
        }
        return [extensionDecl]
    }

    // MARK: - Struct Expansion

    private static func findCustomCodingKeys(in structDecl: StructDeclSyntax) -> EnumDeclSyntax? {
        for member in structDecl.memberBlock.members {
            if let enumDecl = member.decl.as(EnumDeclSyntax.self),
               enumDecl.name.text == "CodingKeys"
            {
                return enumDecl
            }
        }
        return nil
    }

    private static func expandStruct(
        _ structDecl: StructDeclSyntax,
        accessPrefix: String,
        description: ExprSyntax?,
        in context: some MacroExpansionContext
    ) throws -> [DeclSyntax] {
        if let codingKeys = findCustomCodingKeys(in: structDecl) {
            context.diagnose(
                Diagnostic(
                    node: Syntax(codingKeys.name),
                    message: MacroDiagnostic(
                        id: "custom_coding_keys_unsupported",
                        message: "@Schemable structs cannot define custom CodingKeys; conform to Schemable manually with JSONSchema.object so JSON keys stay in sync."
                    )
                )
            )
            return []
        }

        var propertyExprs: [String] = []

        for member in structDecl.memberBlock.members {
            guard let varDecl = member.decl.as(VariableDeclSyntax.self) else {
                continue
            }
            if isStaticOrClass(varDecl) {
                continue
            }

            let guide = extractGuide(from: varDecl.attributes)

            for binding in varDecl.bindings {
                if isComputedProperty(binding) {
                    continue
                }
                guard let identPattern = binding.pattern.as(IdentifierPatternSyntax.self) else {
                    continue
                }
                let propName = identPattern.identifier.text
                guard let typeAnnotation = binding.typeAnnotation else {
                    context.diagnose(
                        Diagnostic(
                            node: Syntax(binding),
                            message: MacroDiagnostic(
                                id: "missing_type_annotation",
                                message: "@Schemable stored property '\(propName)' must declare an explicit type annotation."
                            )
                        )
                    )
                    continue
                }

                let typeText = typeAnnotation.type.trimmedDescription
                var args: [String] = [
                    "\"\(escapeStringLiteral(propName))\"",
                    "(\(typeText)).self",
                ]
                if let descExpr = guide.description {
                    args.append("description: \(descExpr.trimmedDescription)")
                }
                if !guide.constraints.isEmpty {
                    let list = guide.constraints.map { $0.trimmedDescription }.joined(separator: ", ")
                    args.append("constraints: [\(list)]")
                }
                propertyExprs.append("JSONSchema.Property(\(args.joined(separator: ", ")))")
            }
        }

        let descriptionArg = description.map { "description: \($0.trimmedDescription), " } ?? ""
        let propertiesBody: String
        if propertyExprs.isEmpty {
            propertiesBody = "[]"
        } else {
            propertiesBody = "[\n    " + propertyExprs.joined(separator: ",\n    ") + "\n]"
        }

        let decl: DeclSyntax = """
        \(raw: accessPrefix)static let jsonSchema: JSONSchema = .object(\(raw: descriptionArg)\(raw: propertiesBody))
        """
        return [decl]
    }

    // MARK: - Enum Expansion

    private static func hasStringRawValue(_ enumDecl: EnumDeclSyntax) -> Bool {
        enumDecl.inheritanceClause?.inheritedTypes.contains { inherited in
            let name = inherited.type.trimmedDescription
            return name == "String" || name == "Swift.String"
        } ?? false
    }

    private static func collectEnumRawValues(_ enumDecl: EnumDeclSyntax) -> [String] {
        var rawValues: [String] = []
        for member in enumDecl.memberBlock.members {
            guard let caseDecl = member.decl.as(EnumCaseDeclSyntax.self) else {
                continue
            }
            for element in caseDecl.elements where element.parameterClause == nil {
                if let rawValueExpr = element.rawValue?.value {
                    rawValues.append(rawValueExpr.trimmedDescription)
                } else {
                    rawValues.append("\"\(escapeStringLiteral(element.name.text))\"")
                }
            }
        }
        return rawValues
    }

    private static func expandEnum(
        _ enumDecl: EnumDeclSyntax,
        accessPrefix: String,
        description: ExprSyntax?,
        in context: some MacroExpansionContext
    ) throws -> [DeclSyntax] {
        guard hasStringRawValue(enumDecl) else {
            context.diagnose(
                Diagnostic(
                    node: Syntax(enumDecl.name),
                    message: MacroDiagnostic(
                        id: "enum_requires_string_raw_type",
                        message: "@Schemable enums must have a String raw value (for example, 'enum Unit: String')."
                    )
                )
            )
            return []
        }

        for member in enumDecl.memberBlock.members {
            guard let caseDecl = member.decl.as(EnumCaseDeclSyntax.self) else {
                continue
            }
            for element in caseDecl.elements where element.parameterClause != nil {
                context.diagnose(
                    Diagnostic(
                        node: Syntax(element),
                        message: MacroDiagnostic(
                            id: "enum_associated_value_unsupported",
                            message: "@Schemable String enums cannot contain cases with associated values."
                        )
                    )
                )
            }
        }

        let rawValues = collectEnumRawValues(enumDecl)
        guard !rawValues.isEmpty else {
            context.diagnose(
                Diagnostic(
                    node: Syntax(enumDecl.name),
                    message: MacroDiagnostic(
                        id: "enum_requires_cases",
                        message: "@Schemable enums must declare at least one case."
                    )
                )
            )
            return []
        }

        let descriptionArg = description.map { "description: \($0.trimmedDescription), " } ?? ""
        let valuesList = rawValues.joined(separator: ", ")
        let decl: DeclSyntax = """
        \(raw: accessPrefix)static let jsonSchema: JSONSchema = .string(\(raw: descriptionArg)enumValues: [\(raw: valuesList)])
        """
        return [decl]
    }

    // MARK: - AST Helpers

    private struct ExtractedGuide {
        var description: ExprSyntax?
        var constraints: [ExprSyntax] = []
    }

    private static let guideConstraintMembers: Set<String> = [
        "anyOf",
        "intRange",
        "doubleRange",
        "range",
        "minimum",
        "maximum",
        "minLength",
        "maxLength",
        "pattern",
        "count",
        "minItems",
        "maxItems",
    ]

    private static func looksLikeConstraint(_ expr: ExprSyntax) -> Bool {
        let memberExpr: MemberAccessExprSyntax?
        if let call = expr.as(FunctionCallExprSyntax.self) {
            memberExpr = call.calledExpression.as(MemberAccessExprSyntax.self)
        } else {
            memberExpr = expr.as(MemberAccessExprSyntax.self)
        }
        guard let memberExpr else {
            return false
        }
        let memberName = memberExpr.declName.baseName.text
        if !guideConstraintMembers.contains(memberName) {
            return false
        }
        guard let base = memberExpr.base else {
            return true
        }
        let baseName = base.trimmedDescription
        return baseName == "GuideConstraint" || baseName.hasSuffix(".GuideConstraint")
    }

    private static func extractGuide(from attributes: AttributeListSyntax) -> ExtractedGuide {
        var result = ExtractedGuide()
        for element in attributes {
            guard case let .attribute(attr) = element else { continue }
            let name = attr.attributeName.trimmedDescription
            guard name == "Guide" || name.hasSuffix(".Guide") else { continue }
            guard case let .argumentList(args) = attr.arguments else { continue }

            for (index, arg) in args.enumerated() {
                if index == 0 && arg.label == nil && !looksLikeConstraint(arg.expression) {
                    if !arg.expression.is(NilLiteralExprSyntax.self) {
                        result.description = arg.expression
                    }
                } else {
                    result.constraints.append(arg.expression)
                }
            }
        }
        return result
    }

    private static func extractFirstStringArgument(from attribute: AttributeSyntax) -> ExprSyntax? {
        guard case let .argumentList(args) = attribute.arguments, let first = args.first else {
            return nil
        }
        if first.expression.is(NilLiteralExprSyntax.self) {
            return nil
        }
        return first.expression
    }

    private static func accessLevelPrefix(for declaration: some DeclGroupSyntax) -> String {
        for modifier in declaration.modifiers {
            switch modifier.name.tokenKind {
            case .keyword(.public):
                return "public "
            case .keyword(.package):
                return "package "
            default:
                continue
            }
        }
        return ""
    }

    private static func isStaticOrClass(_ varDecl: VariableDeclSyntax) -> Bool {
        varDecl.modifiers.contains { modifier in
            modifier.name.tokenKind == .keyword(.static)
                || modifier.name.tokenKind == .keyword(.class)
        }
    }

    private static func isComputedProperty(_ binding: PatternBindingSyntax) -> Bool {
        guard let accessorBlock = binding.accessorBlock else {
            return false
        }
        switch accessorBlock.accessors {
        case .getter:
            return true
        case let .accessors(list):
            return list.contains { accessor in
                let kind = accessor.accessorSpecifier.tokenKind
                return kind == .keyword(.get) || kind == .keyword(.set)
            }
        }
    }

    private static func escapeStringLiteral(_ text: String) -> String {
        var escaped = ""
        escaped.reserveCapacity(text.count)
        for ch in text {
            switch ch {
            case "\\": escaped += "\\\\"
            case "\"": escaped += "\\\""
            default: escaped.append(ch)
            }
        }
        return escaped
    }
}

private struct MacroDiagnostic: DiagnosticMessage, Sendable {
    let diagnosticID: MessageID
    let message: String
    let severity: DiagnosticSeverity = .error

    init(id: String, message: String) {
        self.diagnosticID = MessageID(domain: "MerryMacros", id: id)
        self.message = message
    }
}
