# NixOS module: installs gliff and gliff-server and enables the GPU userspace
# (Vulkan and VA-API drivers come from hardware.graphics).
self:
{ config, lib, pkgs, ... }:
let
  cfg = config.programs.gliff;
in
{
  options.programs.gliff = {
    enable = lib.mkEnableOption "gliff, a remote desktop that needs only SSH";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "gliff.packages.\${system}.default";
      description = "The gliff package to install.";
    };
    unlockLockedScreen = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Whether gliff-server unlocks a locked GNOME screen for the SSH user
        who connects, and locks it again afterwards.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    hardware.graphics.enable = lib.mkDefault true;
    environment.sessionVariables = lib.mkIf (!cfg.unlockLockedScreen) {
      GLIFF_GNOME_UNLOCK = "0";
    };
    # The screen locks when the server ends, and a link that dies without a
    # word ends it only once sshd notices: after 45 s with this, not hours.
    services.openssh.settings.ClientAliveInterval =
      lib.mkIf cfg.unlockLockedScreen (lib.mkDefault 15);
  };
}
