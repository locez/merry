{
  config,
  lib,
  pkgs,
  ...
}:

let
  inherit (lib)
    filterAttrs
    flatten
    literalExpression
    mapAttrs
    mapAttrsToList
    mkEnableOption
    mkIf
    mkOption
    types
    ;

  cfg = config.programs.merry;
  tomlFormat = pkgs.formats.toml { };

  providerType = types.submodule {
    options = {
      displayName = mkOption {
        type = types.nullOr types.nonEmptyStr;
        default = null;
        description = "Human-readable provider name shown in Merry. Defaults to the alias.";
      };

      defaultModel = mkOption {
        type = types.nullOr types.nonEmptyStr;
        default = null;
        description = "Default model for this provider.";
      };

      type = mkOption {
        type = types.enum [
          "openai-compatible"
          "anthropic"
          "gemini"
          "chatgpt-plan"
        ];
        default = "openai-compatible";
        description = "Provider protocol family.";
      };

      protocol = mkOption {
        type = types.nullOr (
          types.enum [
            "responses"
            "chat_completions"
          ]
        );
        default = null;
        description = "OpenAI-compatible wire protocol. Omit to use `responses`.";
      };

      baseUrl = mkOption {
        type = types.nullOr types.nonEmptyStr;
        default = null;
        description = "Provider API base URL.";
      };

      apiVersion = mkOption {
        type = types.nullOr types.nonEmptyStr;
        default = null;
        description = "Anthropic API version header value.";
      };

      defaultMaxOutputTokens = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        description = "Anthropic default maximum output token count.";
      };

      thinkingBudget = mkOption {
        type = types.nullOr types.ints.unsigned;
        default = null;
        description = "Optional Gemini thinking token budget.";
      };

      filesApiEnabled = mkOption {
        type = types.nullOr types.bool;
        default = null;
        description = "Optional Files API toggle for openai-compatible, anthropic, and gemini providers.";
      };

      reasoningEffort = mkOption {
        type = types.nullOr types.nonEmptyStr;
        default = null;
        description = "Provider reasoning effort preset or custom value.";
      };

      serviceTier = mkOption {
        type = types.nullOr (
          types.enum [
            "ultrafast"
            "fast"
            "priority"
            "flex"
            "default"
            "auto"
            "scale"
          ]
        );
        default = null;
        description = "OpenAI / ChatGPT service tier request value.";
      };

      speed = mkOption {
        type = types.nullOr (
          types.enum [
            "fast"
            "standard"
          ]
        );
        default = null;
        description = "Anthropic Messages API speed mode (`fast` or `standard`).";
      };

      apiKeyFile = mkOption {
        type = types.nullOr types.nonEmptyStr;
        default = null;
        description = ''
          Runtime path to a file containing the API key (required for
          `openai-compatible` and `anthropic` providers; must be `null` for
          `chatgpt-plan`). Relative paths are resolved under
          `$XDG_DATA_HOME/merry/providers`; use an absolute runtime path (for
          example an agenix or sops-nix secret) to keep the key out of the Nix
          store.
        '';
      };

      headers = mkOption {
        type = types.attrsOf types.nonEmptyStr;
        default = { };
        description = ''
          Optional custom HTTP headers sent with inference and model-catalog
          requests for `openai-compatible` and `anthropic` providers (not
          supported for `chatgpt-plan`). Values may reference `''${session_id}`.
          Do not embed secret tokens directly here because Nix Home Manager
          writes `providers.toml` into the world-readable Nix store.
        '';
      };

      extraBody = mkOption {
        inherit (tomlFormat) type;
        default = { };
        description = ''
          Optional static JSON object recursively merged into inference request
          bodies for `openai-compatible` and `anthropic` providers (not
          supported for `chatgpt-plan`; top-level `stream` is forbidden).
        '';
      };
    };
  };

  # TOML has no null value, so unset optional provider attributes are omitted.
  providerConfig = {
    version = 1;
    providers = mapAttrs (
      _: provider:
      filterAttrs (_: value: value != null) {
        display_name = provider.displayName;
        default_model = provider.defaultModel;
        reasoning_effort = provider.reasoningEffort;
        service_tier = provider.serviceTier;
        inherit (provider) speed type protocol;
        base_url = provider.baseUrl;
        api_version = provider.apiVersion;
        default_max_output_tokens = provider.defaultMaxOutputTokens;
        thinking_budget = provider.thinkingBudget;
        files_api_enabled = provider.filesApiEnabled;
        api_key_file = provider.apiKeyFile;
        headers = if provider.headers == { } then null else provider.headers;
        extra_body = if provider.extraBody == { } then null else provider.extraBody;
      }
    ) cfg.providers;
  };

  providerAliasPattern = "[a-z][a-z0-9]*(-[a-z0-9]+)*";
  reservedAliases = [
    "default"
    "managed"
    "retry"
  ];

  providerAssertions = flatten (
    mapAttrsToList (alias: provider: [
      {
        assertion = builtins.match providerAliasPattern alias != null;
        message = "programs.merry.providers.${alias}: provider aliases must start with a lowercase letter and contain only lowercase letters, digits, or single hyphens.";
      }
      {
        assertion = builtins.stringLength alias <= 64;
        message = "programs.merry.providers.${alias}: provider aliases must be at most 64 bytes.";
      }
      {
        assertion = !(builtins.elem alias reservedAliases);
        message = "programs.merry.providers.${alias}: provider aliases may not be named \"default\", \"managed\", or \"retry\".";
      }
      {
        assertion = provider.protocol == null || provider.type == "openai-compatible";
        message = "programs.merry.providers.${alias}.protocol is only valid for openai-compatible providers.";
      }
      {
        assertion =
          provider.serviceTier == null
          || builtins.elem provider.type [
            "openai-compatible"
            "chatgpt-plan"
          ];
        message = "programs.merry.providers.${alias}.serviceTier is only valid for openai-compatible and chatgpt-plan providers.";
      }
      {
        assertion = provider.speed == null || provider.type == "anthropic";
        message = "programs.merry.providers.${alias}.speed is only valid for anthropic providers.";
      }
      {
        assertion =
          provider.type != "chatgpt-plan"
          || provider.serviceTier == null
          || builtins.elem provider.serviceTier [
            "ultrafast"
            "priority"
            "default"
          ];
        message = "programs.merry.providers.${alias}.serviceTier for chatgpt-plan must be one of: ultrafast, priority, default.";
      }
      {
        assertion = provider.serviceTier != "ultrafast" || provider.protocol != "chat_completions";
        message = "programs.merry.providers.${alias}.serviceTier = \"ultrafast\" requires protocol = \"responses\".";
      }
      {
        assertion = provider.apiVersion == null || provider.type == "anthropic";
        message = "programs.merry.providers.${alias}.apiVersion is only valid for anthropic providers.";
      }
      {
        assertion = provider.defaultMaxOutputTokens == null || provider.type == "anthropic";
        message = "programs.merry.providers.${alias}.defaultMaxOutputTokens is only valid for anthropic providers.";
      }
      {
        assertion = provider.thinkingBudget == null || provider.type == "gemini";
        message = "programs.merry.providers.${alias}.thinkingBudget is only valid for gemini providers.";
      }
      {
        assertion = provider.filesApiEnabled == null || provider.type != "chatgpt-plan";
        message = "programs.merry.providers.${alias}.filesApiEnabled is not supported for chatgpt-plan providers.";
      }
      {
        assertion = provider.type != "chatgpt-plan" || provider.apiKeyFile == null;
        message = "programs.merry.providers.${alias}.apiKeyFile must be null for chatgpt-plan providers.";
      }
      {
        assertion = provider.type == "chatgpt-plan" || provider.apiKeyFile != null;
        message = "programs.merry.providers.${alias}.apiKeyFile is required for ${provider.type} providers.";
      }
      {
        assertion = provider.type != "chatgpt-plan" || provider.headers == { };
        message = "programs.merry.providers.${alias}.headers is not supported for chatgpt-plan providers.";
      }
      {
        assertion = provider.type != "chatgpt-plan" || provider.extraBody == { };
        message = "programs.merry.providers.${alias}.extraBody is not supported for chatgpt-plan providers.";
      }
      {
        assertion = !(builtins.hasAttr "stream" provider.extraBody);
        message = "programs.merry.providers.${alias}.extraBody cannot set top-level \"stream\".";
      }
      {
        assertion = !(builtins.hasAttr "" provider.extraBody);
        message = "programs.merry.providers.${alias}.extraBody cannot contain an empty top-level key.";
      }
    ]) cfg.providers
  );

  maxGlobalInstructionsBytes = 65536;

  inlineGlobalInstructions =
    if
      builtins.isAttrs (cfg.settings.global or null)
      && builtins.isString (cfg.settings.global.instructions or null)
    then
      cfg.settings.global.instructions
    else
      null;

  instructionAssertions = [
    {
      assertion = builtins.stringLength cfg.instructions <= maxGlobalInstructionsBytes;
      message = "programs.merry.instructions must be at most 65536 bytes (64 KiB).";
    }
    {
      assertion = cfg.instructions == "" || lib.strings.trim cfg.instructions != "";
      message = "programs.merry.instructions must not be blank or whitespace-only when set.";
    }
    {
      assertion =
        inlineGlobalInstructions == null
        ||
          builtins.stringLength cfg.instructions + builtins.stringLength inlineGlobalInstructions
          <= maxGlobalInstructionsBytes;
      message = "programs.merry.instructions and programs.merry.settings.global.instructions must be at most 65536 bytes (64 KiB) combined.";
    }
  ];
in
{
  options.programs.merry = {
    enable = mkEnableOption "Merry terminal coding agent";

    package = mkOption {
      type = types.nullOr types.package;
      default = pkgs.merry or (pkgs.callPackage ./package.nix { });
      defaultText = literalExpression "pkgs.merry or (pkgs.callPackage ./package.nix { })";
      description = "Merry package to install. Set to `null` to manage configuration files only.";
    };

    settings = mkOption {
      inherit (tomlFormat) type;
      default = { };
      description = ''
        Contents of `$XDG_CONFIG_HOME/merry/config.toml`. See
        `examples/config.toml` in the Merry repository for the full schema.
        Leaving this as `{}` leaves the file unmanaged.
      '';
      example = literalExpression ''
        {
          cli = {
            permission_mode = "auto";
            auto_fallback = "ask";
          };
          updates.check = false;
          browser.allow_local = true;
          skills.roots = [ "skills" ];
          tui.theme.preset = "sakura";
        }
      '';
    };

    instructions = mkOption {
      type = types.lines;
      default = "";
      description = ''
        Optional user-trusted global instructions written to
        `$XDG_CONFIG_HOME/merry/AGENTS.md` (maximum 64 KiB combined with
        `programs.merry.settings.global.instructions`). Multiple Home Manager
        modules may contribute lines that merge automatically. Do not embed
        secrets or tokens here because Nix Home Manager writes this file into
        the world-readable Nix store. Leaving this empty leaves
        `merry/AGENTS.md` unmanaged.
      '';
      example = ''
        Prefer explicit verification before reporting completion.
      '';
    };

    providers = mkOption {
      type = types.attrsOf providerType;
      default = { };
      description = ''
        Declarative provider registry written to
        `$XDG_DATA_HOME/merry/providers/providers.toml`. Provider credentials
        remain in runtime files referenced by `apiKeyFile` and are never
        embedded in the Nix store. Leaving this as `{}` leaves the registry
        unmanaged.
      '';
      example = literalExpression ''
        {
          openai = {
            displayName = "OpenAI";
            defaultModel = "gpt-5";
            baseUrl = "https://api.openai.com/v1";
            apiKeyFile = "/run/agenix/merry-openai-key";
          };
        }
      '';
    };
  };

  config = mkIf cfg.enable {
    assertions = providerAssertions ++ instructionAssertions;

    home.packages = mkIf (cfg.package != null) [ cfg.package ];

    xdg.configFile."merry/config.toml" = mkIf (cfg.settings != { }) {
      source = tomlFormat.generate "merry-config.toml" cfg.settings;
    };

    xdg.configFile."merry/AGENTS.md" = mkIf (cfg.instructions != "") {
      source = pkgs.writeText "merry-AGENTS.md" cfg.instructions;
    };

    xdg.dataFile."merry/providers/providers.toml" = mkIf (cfg.providers != { }) {
      source = tomlFormat.generate "merry-providers.toml" providerConfig;
    };
  };
}
