{ lib, pkgs, ... }:
let
  inherit (lib) mkOption types;

  # A Waywarp bridge instance. Waywarp derives the link name and IPv4 /30 and
  # IPv6 /126 subnets from the index; the namespace side is the gateway.
  warpInstance = types.submodule (
    { config, ... }:
    {
      options = {
        index = mkOption {
          type = types.ints.between 0 63;
          description = "Waywarp instance index; selects link waywarpINDEX and subnet 169.254.1.(4*INDEX)/30";
        };
        imported = mkOption {
          type = types.bool;
          default = false;
          description = "Whether the instance runs a registration imported with `waywarp import`; the unit is skipped until it exists";
        };
        location = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "Required locations, as for `waywarp up --location`";
        };
        via = mkOption {
          type = types.listOf types.str;
          default = [ ];
          description = "Ways to reach the edge, tried in order";
        };
        environmentFile = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "Root-only EnvironmentFile with relay credentials, kept outside the Nix store";
        };
        link = mkOption {
          type = types.str;
          readOnly = true;
          description = "Host-side bridge link";
        };
        gateway = mkOption {
          type = types.str;
          readOnly = true;
          description = "Namespace-side IPv4 address of the bridge link";
        };
        gateway6 = mkOption {
          type = types.str;
          readOnly = true;
          description = "Namespace-side IPv6 address of the bridge link";
        };
      };
      config = {
        link = "waywarp${toString config.index}";
        gateway = "169.254.1.${toString (4 * config.index + 1)}";
        gateway6 = "fd77:6179:7761:7270::${lib.toHexString (4 * config.index + 1)}";
      };
    }
  );
in
{
  options.dotfiles.router = {
    wan = {
      interface = mkOption {
        type = types.str;
        description = "WAN interface name";
      };
      addresses = mkOption {
        type = types.nonEmptyListOf types.str;
        description = "Public IPv4 addresses on the WAN interface; the first is the router's own source address";
      };
      prefixLength = mkOption {
        type = types.ints.between 0 32;
        description = "WAN IPv4 prefix length";
      };
      gateway = mkOption {
        type = types.str;
        description = "WAN IPv4 default gateway";
      };
    };

    lan = {
      interface = mkOption {
        type = types.str;
        description = "Office LAN interface name";
      };
      address = mkOption {
        type = types.str;
        description = "Router IPv4 address on the office LAN";
      };
      prefixLength = mkOption {
        type = types.ints.between 0 32;
        description = "Office LAN IPv4 prefix length";
      };
      cidr = mkOption {
        type = types.str;
        description = "Office LAN IPv4 network in CIDR notation";
      };
      netmask = mkOption {
        type = types.str;
        description = "Office LAN IPv4 netmask";
      };
      domain = mkOption {
        type = types.str;
        description = "Local DNS domain";
      };
      dhcpPool = {
        start = mkOption {
          type = types.str;
          description = "First address in the office DHCP pool";
        };
        end = mkOption {
          type = types.str;
          description = "Last address in the office DHCP pool";
        };
      };
    };

    meshCidr = mkOption {
      type = types.str;
      default = "100.96.0.0/12";
      description = "IPv4 range Cloudflare assigns to Mesh clients";
    };

    be = {
      activity = {
        idleSeconds = mkOption {
          type = types.ints.between 60 86400;
          default = 300;
          description = "Office activity session inactivity window in seconds";
        };
        retentionDays = mkOption {
          type = types.ints.between 1 3650;
          default = 365;
          description = "Retention of completed office activity sessions in days";
        };
      };
      package = mkOption {
        type = types.package;
        default = pkgs.callPackage ./be { };
        description = "Router be package";
      };
      hostname = mkOption {
        type = types.str;
        description = "Canonical HTTPS hostname for device self-service";
      };
      environmentFile = mkOption {
        type = types.str;
        description = "Trusted private shell environment source for CLOUDFLARE_API_TOKEN and CLOUDFLARE_ACCOUNT_ID, loaded at runtime through systemd credentials";
      };
      activityApi = mkOption {
        type = types.nullOr (
          types.submodule {
            options = {
              hostname = mkOption {
                type = types.str;
                description = "Canonical HTTPS hostname for the dedicated read-only activity capability API";
              };
              address = mkOption {
                type = types.str;
                description = "WAN IPv4 bind address for the dedicated read-only activity API";
              };
              port = mkOption {
                type = types.port;
                default = 443;
                description = "HTTPS port for the dedicated read-only activity API";
              };
              allowedSources = mkOption {
                type = types.nonEmptyListOf types.str;
                description = "IPv4 CIDR prefixes allowed to reach the dedicated read-only activity API";
              };
            };
          }
        );
        default = null;
        description = "Optional dedicated read-only HTTPS listener serving only /api/activity capability reads";
      };
    };

    upstreams = mkOption {
      description = "Named IPv4 Internet exits available to downstream devices";
      type = types.attrsOf (
        types.submodule {
          options = {
            label = mkOption { type = types.str; };
            interface = mkOption { type = types.str; };
            gateway = mkOption { type = types.str; };
            forcedDestinations = mkOption {
              type = types.listOf types.str;
              default = [ ];
              description = "IPv4 destination networks that always use this upstream instead of device route preferences";
            };
            table = mkOption { type = types.ints.between 1 2147483647; };
            id = mkOption { type = types.ints.between 1 254; };
          };
        }
      );
    };

    ingresses = mkOption {
      description = "Source-address scopes and return paths for device routing";
      type = types.attrsOf (
        types.submodule {
          options = {
            label = mkOption { type = types.str; };
            interface = mkOption { type = types.str; };
            network = mkOption { type = types.str; };
            gateway = mkOption {
              type = types.nullOr types.str;
              default = null;
            };
            kind = mkOption {
              type = types.enum [
                "office"
                "mesh"
              ];
            };
            defaultUpstream = mkOption { type = types.str; };
            returnId = mkOption { type = types.ints.between 1 255; };
            returnTable = mkOption { type = types.ints.between 1 2147483647; };
          };
        }
      );
    };

    warp = mkOption {
      type = types.attrsOf warpInstance;
      description = "Named Waywarp Mesh nodes and exit instances";
    };

    officeDetection = {
      address = mkOption {
        type = types.str;
        description = "Cloudflare office-detection IPv4 address";
      };
      cidr = mkOption {
        type = types.str;
        description = "Cloudflare office-detection address in CIDR notation";
      };
      port = mkOption {
        type = types.port;
        description = "Cloudflare office-detection HTTPS port";
      };
    };
  };
}
