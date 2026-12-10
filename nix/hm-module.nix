# Home-manager module for Medict speech-to-text
#
# Provides a systemd user service for autostart.
# Usage: imports = [ medict.homeManagerModules.default ];
#        services.medict.enable = true;
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.medict;
in
{
  options.services.medict = {
    enable = lib.mkEnableOption "Medict speech-to-text user service";

    package = lib.mkOption {
      type = lib.types.package;
      defaultText = lib.literalExpression "medict.packages.\${system}.medict";
      description = "The Medict package to use.";
    };
  };

  config = lib.mkIf cfg.enable {
    systemd.user.services.medict = {
      Unit = {
        Description = "Medict speech-to-text";
        After = [ "graphical-session.target" ];
        PartOf = [ "graphical-session.target" ];
      };
      Service = {
        ExecStart = "${cfg.package}/bin/medict";
        Restart = "on-failure";
        RestartSec = 5;
      };
      Install.WantedBy = [ "graphical-session.target" ];
    };
  };
}
