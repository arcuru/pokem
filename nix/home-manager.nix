{
  config,
  lib,
  pkgs,
  ...
}:
with lib; let
  cfg = config.services.pokem;
  yamlFormat = pkgs.formats.yaml {};
in {
  options.services.pokem = {
    enable = mkEnableOption "pokem service";
    package = mkOption {
      type = types.package;
      default = pkgs.pokem;
      example = literalExample "pkgs.pokem";
      description = "Package for the pokem service.";
    };
    settings = mkOption {
      type = yamlFormat.type;
      default = {};
      example = literalExpression ''
        {
          matrix = {
            homeserver_url = "https://matrix.example.org";
            username = "pokem";
            allow_list = "@me:example.org|@myfriend:example.org";
          };
        }
      '';
      description = ''
        Configuration for pokem. These settings are written to the Nix store;
        do not include passwords or other secrets. See the pokem documentation
        for first-time Matrix login.
      '';
    };
  };
  config = mkIf cfg.enable {
    systemd.user.services.pokem = {
      Unit = {
        Description = "Pokem Service";
        After = ["network-online.target"];
      };

      Service = {
        Environment = "RUST_LOG=error";
        ExecStart = "${cfg.package}/bin/pokem --daemon --config ${yamlFormat.generate "config.yml" (cfg.settings)}";
        Restart = "always";
      };

      Install.WantedBy = ["default.target"];
    };
  };
}
