# Home Manager module: installs time-machine-excluder, writes its config
# from `settings` and runs its background agent.
self:
{
  config,
  lib,
  options,
  pkgs,
  ...
}:
let
  cfg = config.services.time-machine-excluder;
  toml = pkgs.formats.toml { };

  # Home Manager starts an agent through `/bin/sh -c`, so that it waits for
  # the nix store to be mounted, and macOS then lists the agent as "sh" under
  # Login Items. Newer versions can start it through a script named after the
  # agent instead. That is asked for where it exists: the name is what tells
  # the user what this agent is, and an agent started too early is started
  # again by launchd (KeepAlive).
  namedLauncher = (options.launchd.agents.type.getSubOptions [ ]) ? waitForNixStore;

  # Where the config is linked, and where the agent is told to read it. The
  # agent is given the path rather than left to its default: a named file
  # that goes missing for a moment (links are replaced one by one when a
  # generation is activated) is an error it waits out, not a reason to fall
  # back to the defaults and scan the whole home directory.
  configPath = "${config.xdg.configHome}/time-machine-excluder/config.toml";

  # The program reads the file once here, so a mistake in `settings` fails
  # the build instead of an agent that launchd keeps restarting.
  configFile = pkgs.runCommand "time-machine-excluder-config.toml" { } ''
    cp ${toml.generate "config.toml" cfg.settings} $out
    ${lib.getExe cfg.package} --config $out rules > /dev/null
  '';

  log = "${config.home.homeDirectory}/Library/Logs/time-machine-excluder.log";
in
{
  options.services.time-machine-excluder = {
    enable = lib.mkEnableOption "time-machine-excluder, which keeps dependency and build directories out of Time Machine backups";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "time-machine-excluder.packages.\${pkgs.stdenv.hostPlatform.system}.default";
      description = "The time-machine-excluder package to use.";
    };

    settings = lib.mkOption {
      type = toml.type;
      default = { };
      example = lib.literalExpression ''
        {
          roots = [ "~/code" ];
          keep = [ "~/code/legacy" ];
          caches.builtin = true;
        }
      '';
      description = ''
        What goes into {file}`$XDG_CONFIG_HOME/time-machine-excluder/config.toml`.
        The keys are those of `config.example.toml`; a key the program does
        not know fails the build.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      (lib.hm.assertions.assertPlatform "services.time-machine-excluder" pkgs lib.platforms.darwin)
    ];

    home.packages = [ cfg.package ];

    xdg.configFile."time-machine-excluder/config.toml".source = configFile;

    # The same agent `time-machine-excluder service install` sets up, under
    # the same label and with the same log, so `service status`, `doctor` and
    # `undo --all` find it. Do not run `service install` on top of it.
    #
    # A change to `settings` does not touch this definition, so nothing
    # restarts the agent from outside: it notices the new config file itself.
    launchd.agents.time-machine-excluder = {
      enable = true;
      config = {
        Label = "time-machine-excluder.agent";
        ProgramArguments = [
          (lib.getExe cfg.package)
          "--config"
          configPath
          "watch"
        ];
        RunAtLoad = true;
        KeepAlive = true;
        ProcessType = "Background";
        LowPriorityIO = true;
        StandardOutPath = log;
        StandardErrorPath = log;
      };
    }
    // lib.optionalAttrs namedLauncher { waitForNixStore = false; };
  };
}
