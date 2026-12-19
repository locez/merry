{
  self,
  pkgs,
}:

let
  inherit (pkgs) lib;
  inherit (pkgs.stdenv.hostPlatform) system;

  nixSrc = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../flake.nix
      ../nix
    ];
  };

  hmStub = {
    options = {
      assertions = lib.mkOption {
        type = lib.types.listOf lib.types.unspecified;
        default = [ ];
      };
      home.packages = lib.mkOption {
        type = lib.types.listOf lib.types.package;
        default = [ ];
      };
      xdg.configFile = lib.mkOption {
        type = lib.types.attrsOf lib.types.unspecified;
        default = { };
      };
      xdg.dataFile = lib.mkOption {
        type = lib.types.attrsOf lib.types.unspecified;
        default = { };
      };
    };
  };

  evalCase =
    pkgsArg: modules:
    (lib.evalModules {
      specialArgs = {
        pkgs = pkgsArg;
      };
      modules = [ hmStub ] ++ modules;
    }).config;

  failedMessages = cfg: map (a: a.message) (builtins.filter (a: !a.assertion) cfg.assertions);

  hasMessage = needle: messages: builtins.any (msg: lib.hasInfix needle msg) messages;

  validCfg = evalCase pkgs [
    self.homeManagerModules.default
    {
      programs.merry = {
        enable = true;
        settings = {
          cli = {
            permission_mode = "auto";
            auto_fallback = "ask";
          };
          providers.default = {
            provider = "openai";
            model = "gpt-5";
          };
        };
        providers = {
          openai = {
            displayName = "OpenAI";
            defaultModel = "gpt-5";
            baseUrl = "https://api.openai.com/v1";
            serviceTier = "ultrafast";
            apiKeyFile = "/run/agenix/merry-openai-key";
            headers = {
              "X-Session" = "\${session_id}";
            };
            extraBody = {
              store = false;
              reasoning.summary = "auto";
            };
          };
          claude = {
            type = "anthropic";
            speed = "fast";
            apiVersion = "2023-06-01";
            defaultMaxOutputTokens = 8192;
            apiKeyFile = "/run/agenix/merry-anthropic-key";
          };
          chatgpt = {
            type = "chatgpt-plan";
            serviceTier = "priority";
          };
        };
      };
    }
  ];

  dupImportCfg = evalCase pkgs [
    self.homeManagerModules.default
    self.homeManagerModules.merry
    { programs.merry.enable = true; }
  ];

  pkgsWithOverlay = pkgs.extend (
    _: prev: {
      merry = prev.hello;
    }
  );
  overlayCfg = evalCase pkgsWithOverlay [
    self.homeManagerModules.default
    { programs.merry.enable = true; }
  ];

  configOnlyCfg = evalCase pkgs [
    self.homeManagerModules.default
    {
      programs.merry = {
        enable = true;
        package = null;
      };
    }
  ];

  disabledCfg = evalCase pkgs [
    self.homeManagerModules.default
    {
      programs.merry = {
        enable = false;
        providers.default = {
          type = "openai-compatible";
        };
      };
    }
  ];

  mergedInstructionsCfg = evalCase pkgs [
    self.homeManagerModules.default
    {
      programs.merry = {
        enable = true;
        instructions = "Line from base module.";
      };
    }
    { programs.merry.instructions = "Line from host module."; }
  ];

  maxInstructionsChunk = lib.concatStrings (builtins.genList (_: "a") 65536);
  instructionFailuresFor =
    attrs:
    failedMessages (
      evalCase pkgs [
        self.homeManagerModules.default
        {
          programs.merry = {
            enable = true;
          }
          // attrs;
        }
      ]
    );
  oversizedInstructionsMessages = instructionFailuresFor {
    instructions = "${maxInstructionsChunk}x";
  };
  combinedOversizedInstructionsMessages = instructionFailuresFor {
    instructions = maxInstructionsChunk;
    settings.global.instructions = "x";
  };
  blankInstructionsMessages = instructionFailuresFor { instructions = "   \n\t  "; };

  longAlias = lib.concatStrings (builtins.genList (_: "a") 65);
  invalidMessages = failedMessages (
    evalCase pkgs [
      self.homeManagerModules.default
      {
        programs.merry = {
          enable = true;
          providers = {
            Bad = {
              apiKeyFile = "/run/key";
            };
            default = {
              apiKeyFile = "/run/key";
            };
            "${longAlias}" = {
              apiKeyFile = "/run/key";
            };
            openai-bad = {
              type = "openai-compatible";
              protocol = "chat_completions";
              serviceTier = "ultrafast";
              speed = "fast";
              apiVersion = "2023-06-01";
              defaultMaxOutputTokens = 1024;
              extraBody = {
                stream = false;
                "" = 1;
              };
            };
            anthropic-bad = {
              type = "anthropic";
              protocol = "responses";
              serviceTier = "priority";
            };
            chatgpt-bad = {
              type = "chatgpt-plan";
              serviceTier = "fast";
              apiKeyFile = "/run/key";
              headers."X-Test" = "1";
              extraBody.store = true;
            };
          };
        };
      }
    ]
  );

  expectedFailures = [
    "programs.merry.providers.Bad: provider aliases must start with a lowercase letter"
    "programs.merry.providers.default: provider aliases may not be named"
    "programs.merry.providers.${longAlias}: provider aliases must be at most 64 bytes."
    "programs.merry.providers.openai-bad.serviceTier = \"ultrafast\" requires protocol = \"responses\"."
    "programs.merry.providers.openai-bad.speed is only valid for anthropic providers."
    "programs.merry.providers.openai-bad.apiVersion is only valid for anthropic providers."
    "programs.merry.providers.openai-bad.defaultMaxOutputTokens is only valid for anthropic providers."
    "programs.merry.providers.openai-bad.apiKeyFile is required for openai-compatible providers."
    "programs.merry.providers.openai-bad.extraBody cannot set top-level \"stream\"."
    "programs.merry.providers.openai-bad.extraBody cannot contain an empty top-level key."
    "programs.merry.providers.anthropic-bad.protocol is only valid for openai-compatible providers."
    "programs.merry.providers.anthropic-bad.serviceTier is only valid for openai-compatible and chatgpt-plan providers."
    "programs.merry.providers.anthropic-bad.apiKeyFile is required for anthropic providers."
    "programs.merry.providers.chatgpt-bad.serviceTier for chatgpt-plan must be one of: ultrafast, priority, default."
    "programs.merry.providers.chatgpt-bad.apiKeyFile must be null for chatgpt-plan providers."
    "programs.merry.providers.chatgpt-bad.headers is not supported for chatgpt-plan providers."
    "programs.merry.providers.chatgpt-bad.extraBody is not supported for chatgpt-plan providers."
  ];

  moduleAssertionsPass =
    assert lib.assertMsg (failedMessages validCfg == [ ])
      "valid Home Manager config had unexpected assertion failures: ${builtins.toJSON (failedMessages validCfg)}";
    assert lib.assertMsg (
      dupImportCfg.programs.merry.package.drvPath == self.packages.${system}.merry.drvPath
    ) "duplicate module import did not resolve to self.packages.${system}.merry";
    assert lib.assertMsg (
      overlayCfg.programs.merry.package.drvPath == pkgs.hello.drvPath
    ) "overlay pkgs.merry should take precedence over flake default package";
    assert lib.assertMsg (
      configOnlyCfg.programs.merry.package == null
      && configOnlyCfg.home.packages == [ ]
      && configOnlyCfg.xdg.configFile == { }
      && configOnlyCfg.xdg.dataFile == { }
    ) "config-only Home Manager mode should not install package or unmanaged XDG files";
    assert lib.assertMsg (
      disabledCfg.assertions == [ ] && disabledCfg.home.packages == [ ]
    ) "disabled Home Manager module should emit no assertions or packages";
    assert lib.assertMsg (
      !(builtins.hasAttr "merry/AGENTS.md" validCfg.xdg.configFile)
    ) "empty programs.merry.instructions should leave merry/AGENTS.md unmanaged";
    assert lib.assertMsg (
      failedMessages mergedInstructionsCfg == [ ]
      && builtins.hasAttr "merry/AGENTS.md" mergedInstructionsCfg.xdg.configFile
    ) "valid merged programs.merry.instructions should pass and manage merry/AGENTS.md";
    assert lib.assertMsg
      (hasMessage "programs.merry.instructions must be at most 65536 bytes (64 KiB)." oversizedInstructionsMessages)
      "oversized programs.merry.instructions should fail assertion";
    assert lib.assertMsg
      (hasMessage "programs.merry.instructions and programs.merry.settings.global.instructions must be at most 65536 bytes (64 KiB) combined." combinedOversizedInstructionsMessages)
      "combined oversized instructions should fail assertion";
    assert lib.assertMsg
      (hasMessage "programs.merry.instructions must not be blank or whitespace-only when set." blankInstructionsMessages)
      "whitespace-only programs.merry.instructions should fail assertion";
    assert lib.assertMsg (builtins.all (needle: hasMessage needle invalidMessages)
      expectedFailures
    ) "missing expected Home Manager assertion failure(s); got: ${builtins.toJSON invalidMessages}";
    true;
in
{
  formatting = pkgs.runCommand "merry-nix-formatting-check" { } ''
    ${lib.getExe pkgs.nixfmt-rs} --check ${nixSrc}
    touch "$out"
  '';

  home-manager-module =
    assert moduleAssertionsPass;
    pkgs.runCommand "merry-home-manager-module-check" { } ''
      config_file=${validCfg.xdg.configFile."merry/config.toml".source}
      providers_file=${validCfg.xdg.dataFile."merry/providers/providers.toml".source}
      instructions_file=${mergedInstructionsCfg.xdg.configFile."merry/AGENTS.md".source}

      grep -Fq 'permission_mode = "auto"' "$config_file"
      grep -Fq 'provider = "openai"' "$config_file"
      grep -Fq 'Line from base module.' "$instructions_file"
      grep -Fq 'Line from host module.' "$instructions_file"
      grep -Fq 'version = 1' "$providers_file"
      grep -Fq '[providers.openai]' "$providers_file"
      grep -Fq '[providers.openai.headers]' "$providers_file"
      grep -Fq 'X-Session = "''${session_id}"' "$providers_file"
      grep -Fq '[providers.openai.extra_body]' "$providers_file"
      grep -Fq '[providers.claude]' "$providers_file"
      grep -Fq 'speed = "fast"' "$providers_file"
      grep -Fq '[providers.chatgpt]' "$providers_file"
      grep -Fq 'type = "chatgpt-plan"' "$providers_file"

      touch "$out"
    '';
}
