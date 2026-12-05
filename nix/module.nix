{ config, lib, pkgs, ngitGraspSourceRevision ? "unknown", ... }:

with lib;

let
  # Build ngit-grasp package (shared across all instances)
  ngit-grasp = pkgs.rustPlatform.buildRustPackage {
    pname = "ngit-grasp";
    version = "3.2.0";
    src = ../.;
    NGIT_BUILD_REVISION = ngitGraspSourceRevision;
    cargoLock = {
      lockFile = ../Cargo.lock;
    };

    nativeBuildInputs = with pkgs; [ pkg-config ];
    buildInputs = with pkgs; [ openssl ];

    # Disable tests during Nix build (many require git in PATH for sandboxing)
    # Tests run successfully in dev environment and CI where git is available
    doCheck = false;
  };

  relayOwnerNsecCredential = "relay_owner_nsec";

  # Per-instance options
  instanceOptions = { name, config, options, ... }: {
    imports = [
      ./legacy-mirror-selectors.nix
      (mkChangedOptionModule [ "archiveReadOnly" ] [ "mirrorMode" ] (cfg:
        mkIf (cfg.archiveReadOnly != null) (mkOverride options.archiveReadOnly.highestPrio
          (if cfg.archiveReadOnly then "only" else "alongside"))))
    ];
    options = {
      warnings = mkOption { type = types.listOf types.str; default = [ ]; internal = true; };

      enable = mkEnableOption "this ngit-grasp instance";

      blossomProxyUrl = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Forward Blossom HTTP routes to this fixed backend; null disables forwarding.";
      };

      blossomPublicUrl = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Public Blossom origin when forwarding; defaults to https://NGIT_DOMAIN/.";
      };

      blossomProxyMaxBodyBytes = mkOption {
        type = types.ints.positive;
        default = 2147483648;
        description = "Maximum forwarded request body size in bytes.";
      };

      blossomProxyConcurrency = mkOption {
        type = types.ints.positive;
        default = 32;
        description = "Maximum simultaneous forwarded requests, including streaming responses.";
      };

      blossomProxyTimeoutSecs = mkOption {
        type = types.ints.positive;
        default = 300;
        description = "Total deadline for each forwarded request and response, in seconds (maximum 86400).";
      };

      blossomEnabled = mkOption {
        type = types.bool;
        default = false;
        description = "Enable repository-scoped Blossom retention (requires a repository selection).";
      };

      blossomServerUrl = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Keeper Blossom server base URL.";
      };

      blossomReleaseStrays = mkOption {
        type = types.bool;
        default = true;
        description = "Release keeper-owned blobs missing from the retention index after the stray grace period.";
      };

      blossomAuthServer = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Override the hostname in Blossom authorization server tags.";
      };

      blossomServerHashShortCircuit = mkOption {
        type = types.bool;
        default = false;
        description = "Use bodyless hash-only upload to claim existing blobs.";
      };

      blossomServerMirror = mkOption {
        type = types.bool;
        default = true;
        description = "Use BUD-04 mirroring, with verified upload fallback.";
      };

      blossomServerList = mkOption {
        type = types.bool;
        default = false;
        description = "Use authenticated ownership listing for reconciliation.";
      };

      blossomPolicyFile = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional TOML retention class and plan overrides.";
      };

      blossomBudgetFile = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional TOML fair CI budget policy; absent preserves legacy shared pools.";
      };

      blossomTotalMemberBytes = mkOption {
        type = types.ints.unsigned;
        default = 53687091200;
        description = "Total bytes retained for maintainers and members; zero is unlimited.";
      };

      blossomTotalNonMemberBytes = mkOption {
        type = types.ints.unsigned;
        default = 10737418240;
        description = "Total bytes retained for other authors; zero is unlimited.";
      };

      blossomHistoryRetentionSecs = mkOption {
        type = types.ints.unsigned;
        default = 86400;
        description = "Rollback-history blob retention in seconds.";
      };

      blossomServerConcurrency = mkOption {
        type = types.ints.unsigned;
        default = 4;
        description = "Initial keeper request concurrency.";
      };

      blossomServerPerMinute = mkOption {
        type = types.ints.unsigned;
        default = 120;
        description = "Keeper requests per minute; zero is unlimited.";
      };

      blossomSourceHostConcurrency = mkOption {
        type = types.ints.unsigned;
        default = 2;
        description = "Concurrent source requests per host.";
      };

      blossomSourceHostPerMinute = mkOption {
        type = types.ints.unsigned;
        default = 30;
        description = "Source requests per host per minute; zero is unlimited.";
      };

      blossomSourceConcurrencyTotal = mkOption {
        type = types.ints.unsigned;
        default = 8;
        description = "Total concurrent source requests.";
      };

      blossomSourceMinKibPerMinute = mkOption {
        type = types.ints.unsigned;
        default = 64;
        description = "Minimum source throughput in KiB/minute; zero disables.";
      };

      blossomTickIntervalSecs = mkOption {
        type = types.ints.unsigned;
        default = 30;
        description = "Background retention tick interval in seconds.";
      };

      blossomSweepBatch = mkOption {
        type = types.ints.unsigned;
        default = 256;
        description = "Maximum rows processed per sweep page.";
      };

      blossomReconcileIntervalSecs = mkOption {
        type = types.ints.unsigned;
        default = 86400;
        description = "Keeper ownership reconciliation interval in seconds.";
      };

      blossomVerifyIntervalSecs = mkOption {
        type = types.ints.unsigned;
        default = 86400;
        description = "Retained blob verification interval in seconds.";
      };

      blossomVerifySample = mkOption {
        type = types.ints.unsigned;
        default = 200;
        description = "Maximum retained blobs verified per pass.";
      };

      blossomStrayGraceSecs = mkOption {
        type = types.ints.unsigned;
        default = 604800;
        description = "Grace before releasing unindexed keeper ownership, in seconds.";
      };

      blossomAuthLifetimeSecs = mkOption {
        type = types.ints.unsigned;
        default = 300;
        description = "Lifetime of signed Blossom authorization tokens in seconds.";
      };

      blossomRetainMaxAttempts = mkOption {
        type = types.ints.unsigned;
        default = 8;
        description = "Attempts before parking a permanent retain failure.";
      };

      blossomServerProbe = mkOption {
        type = types.enum [ "auto" "always" "never" ];
        default = "auto";
        description = "Startup capability probe mode: auto, always or never.";
      };

      blossomServerExternal = mkOption {
        type = types.bool;
        default = false;
        description = "External provider account (auto probe skips uploading test blobs).";
      };

      blossomServerConcurrencyMax = mkOption {
        type = types.ints.unsigned;
        default = 16;
        description = "Maximum adaptive keeper concurrency.";
      };

      blossomRefusedRetryMinSecs = mkOption {
        type = types.ints.unsigned;
        default = 3600;
        description = "Minimum interval before retrying refused admission, in seconds.";
      };

      blossomBackfillEventsPerTick = mkOption {
        type = types.ints.unsigned;
        default = 500;
        description = "Historical events scanned per tick; zero is unlimited.";
      };

      blossomBackfillRetainsPerMinute = mkOption {
        type = types.ints.unsigned;
        default = 20;
        description = "Backfill retain operations per minute; zero is unlimited.";
      };

      blossomBackfillBytesPerHour = mkOption {
        type = types.ints.unsigned;
        default = 2147483648;
        description = "Backfill bytes admitted per hour; zero is unlimited.";
      };

      blossomSyncAll = mkOption {
        type = types.bool;
        default = false;
        description = "Retain blobs for all hosted repositories; explicit opt-in, disabled by default.";
      };

      blossomSyncWhitelist = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = "Repository selection: npub or npub/identifier entries.";
      };

      blossomKeeperNsecFile = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Dedicated keeper secret key file; otherwise use a systemd credential, environment or persistent generated key.";
      };


      domain = mkOption {
        type = types.str;
        example = "ngit.example.com";
        description =
          "Domain where this relay is hosted (used in GRASP validation)";
      };

      basePath = mkOption {
        type = types.str;
        default = "/";
        example = "/grasp";
        description = ''
          Public URL path where this relay is mounted. Use "/" for a
          domain-root deployment or a normalized path such as "/grasp".
        '';
      };

      bindAddress = mkOption {
        type = types.str;
        default = "127.0.0.1";
        description = "IP address to bind to";
      };

      trustedProxyCidrs = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "127.0.0.1/32" "::1/128" "10.0.0.0/8" ];
        description = ''
          IP address ranges for reverse proxies whose Forwarded,
          X-Forwarded-For, or X-Real-IP headers may identify WebSocket
          clients. Leave empty unless ngit-grasp is behind a trusted proxy.
          Keep the backend unreachable from untrusted networks and include
          every trusted proxy hop needed to resolve a forwarding chain.
        '';
      };

      port = mkOption {
        type = types.port;
        default = 7334;
        description = "Port to listen on";
      };

      dataDir = mkOption {
        type = types.path;
        default = "/var/lib/ngit-grasp-${name}";
        description = "Base directory for data storage";
      };

      relayName = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "My GRASP Relay";
        description =
          "Relay name for NIP-11 (defaults to \${domain} grasp relay)";
      };

      relayDescription = mkOption {
        type = types.str;
        default = "Git Nostr Relay - a grasp implementation";
        description = "Relay description for NIP-11";
      };

      relayOwnerNsecFile = mkOption {
        type = types.nullOr types.path;
        default = null;
        example = "/run/agenix/ngit-grasp-relay-owner-nsec";
        description = ''
          Runtime secret file containing the relay owner's nsec (private key),
          used for the NIP-05 root identity when served at the domain root,
          startup kind-0/kind-10002 seeding, trusted service-event
          admission, NIP-11 relay information, and relay authentication.
          The service receives it as a systemd credential named
          `${relayOwnerNsecCredential}`, so the secret is never placed in the
          process command line.

          Leave this null to use relayOwnerNsec or to load/generate
          .relay-owner.nsec in dataDir. If set, point it at a runtime secret
          file (agenix, sops-nix, etc.), not a Nix-store path.
          ngit-grasp does not modify this external source file; its ownership
          and permissions remain the operator or secret manager's responsibility.
        '';
      };

      relayOwnerNsec = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "nsec1...";
        description = ''
          Relay owner's nsec (private key) for the NIP-05 root identity when
          served at the domain root, startup kind-0/kind-10002 seeding,
          trusted service-event admission, NIP-11 relay information, signing,
          and authentication.
          Less secure than relayOwnerNsecFile as it ends up in nix store.
          Only used if relayOwnerNsecFile is not set.
        '';
      };

      syncBootstrapRelayUrl = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "wss://relay.ngit.dev";
        description = "Bootstrap relay URL to sync from on startup (optional)";
      };

      syncPlusEnabled = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Enable GRASP-03 Sync+ mailbox discovery on top of proactive
          GRASP-02 sync. This has no effect unless the relay service, and
          therefore its proactive sync manager, is enabled.
        '';
      };

      userIndexRelays = mkOption {
        type = types.listOf types.str;
        default = [
          "wss://purplepag.es"
          "wss://index.hzrd149.com"
          "wss://indexer.coracle.social"
        ];
        description = ''
          Relays receiving the relay-owner kind-0/kind-10002 identity events
          and used to discover eligible accepted repository participants'
          NIP-65 relay lists.
        '';
      };

      syncPlusFallbackRelays = mkOption {
        type = types.listOf types.str;
        default = [
          "wss://relay.ditto.pub"
          "wss://relay.damus.io"
          "wss://nos.lol"
          "wss://relay.primal.net"
        ];
        description = ''
          Bounded inbox fallback relays used for eligible Sync+ authors only
          after a user-index query succeeds without a NIP-65 relay list.
        '';
      };

      syncRecursiveDescendantLimit = mkOption {
        type = types.ints.positive;
        default = 500;
        description = ''
          Soft limit on recursive query-frontier members below each event
          which directly tags a repository root. Direct root-tagging events
          do not consume the limit.
        '';
      };

      databaseBackend = mkOption {
        type = types.enum [ "lmdb" "memory" ];
        default = "lmdb";
        description = ''
          Database backend type:
          - lmdb: LMDB backend (persistent, general purpose)
          - memory: In-memory database (fastest, no persistence)
        '';
      };

      startupIntegrityIdentifiers = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "repo-one" "repo-two" ];
        description = ''
          Repository identifiers checked by the automatic startup storage-
          and authorization-integrity passes. An empty list checks every
          installed identifier family and is required for a complete sweep.
          A non-empty list is intended only for staged validation.
        '';
      };

      metricsEnabled = mkOption {
        type = types.bool;
        default = true;
        description = "Enable Prometheus metrics endpoint at /metrics";
      };

      metricsConnectionPerIpAbuseThreshold = mkOption {
        type = types.int;
        default = 10;
        description =
          "Connections per IP before flagging as potential abuse in metrics";
      };

      metricsTopNRepos = mkOption {
        type = types.int;
        default = 10;
        description = "Number of top bandwidth repos to track in metrics";
      };

      logLevel = mkOption {
        type = types.str;
        default = "info";
        example = "debug";
        description = ''
          Application logging level or explicit tracing filter expression.
          Bare levels keep dependency logging at warn.
          Can be a simple level (trace, debug, info, warn, error) or a filter expression.
          Examples: "info", "debug", "ngit_grasp=debug,actix_web=info"
        '';
      };

      syncMaxBackoffSecs = mkOption {
        type = types.int;
        default = 3600;
        description =
          "Maximum backoff time in seconds for sync relay reconnection (default: 1 hour)";
      };

      syncDisconnectCheckIntervalSecs = mkOption {
        type = types.int;
        default = 60;
        description = "Interval in seconds for checking disconnected relays";
      };

      syncBaseBackoffSecs = mkOption {
        type = types.int;
        default = 5;
        description = "Base backoff time in seconds for relay reconnection";
      };

      syncDisableNegentropy = mkOption {
        type = types.bool;
        default = false;
        description = "Disable NIP-77 negentropy sync (use REQ+EOSE instead)";
      };

      syncAllowNonGlobalTargets = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Allow event-directed sync targets that are not globally reachable
          (loopback, private, link-local addresses and local hostnames).
          Disables the SSRF protection for untrusted announcement/PR URLs;
          intended only for tests and closed development networks. The
          operator-configured bootstrap relay is always allowed regardless.
        '';
      };

      rejectedHotCacheDurationSecs = mkOption {
        type = types.int;
        default = 120;
        description =
          "Hot cache duration in seconds for rejected announcements (default: 2 minutes)";
      };

      rejectedColdIndexExpirySecs = mkOption {
        type = types.int;
        default = 604800;
        description =
          "Cold index expiry in seconds for rejected announcements (default: 7 days)";
      };

      naughtyListExpirationHours = mkOption {
        type = types.int;
        default = 12;
        description = "Hours before removing relay from naughty list";
      };

      holdingRetentionSecs = mkOption {
        type = types.int;
        default = 7776000;
        description =
          "Retention window in seconds for deleted events in holding DB (default: 90 days)";
      };

      holdingCleanupIntervalSecs = mkOption {
        type = types.int;
        default = 86400;
        description =
          "Interval in seconds between holding DB and deletion-request retention cleanup passes (default: 24 hours)";
      };

      deletionRequestRetention = {
        unusedServedSecs = mkOption {
          type = types.ints.positive;
          default = 2592000;
          description = ''
            Time in seconds an unused deletion or vanish request remains served
            from relay-observed first_seen_at (default: 30 days). Production
            periods should be at least one day; sub-day values are for tests.
          '';
        };

        unusedUnservedGatingAdditionalSecs = mkOption {
          type = types.ints.positive;
          default = 15552000;
          description = ''
            Additional time in seconds after unused serving ends that a deletion
            or vanish request remains unserved but eligible to gate admission
            (default: 180 days). Production periods should be at least one day;
            sub-day values are for tests.
          '';
        };

        usedServedAfterLastUsedSecs = mkOption {
          type = types.ints.positive;
          default = 23328000;
          description = ''
            Normal-mode time in seconds a used deletion or vanish request
            remains served after last_used_at (default: 270 days, 9 fixed
            30-day months). Used requests remain served indefinitely when
            deletionRequestDisrespector is enabled. Production periods should
            be at least one day; sub-day values are for tests.
          '';
        };

        usedUnservedGatingAdditionalSecs = mkOption {
          type = types.ints.positive;
          default = 7776000;
          description = ''
            Additional normal-mode time in seconds after used serving ends that
            a deletion or vanish request remains unserved but continues gating
            admission (default: 90 days, 3 fixed 30-day months). This duration
            does not expire used requests when deletionRequestDisrespector is
            enabled. Production periods should be at least one day; sub-day
            values are for tests.
          '';
        };
      };

      mirrorSelectorEnvironment = mkOption {
        internal = true;
        readOnly = true;
        type = types.attrsOf types.str;
        # Preserve the source spelling so the relay applies its legacy default
        # only to instances still configured with archive selectors.
        default = let
          key = option: suffix: active: let
            # definitionsWithLocations contains only contributions that survived
            # priority resolution. An empty list or false contributes no selection.
            selected = filter (def: active def.value) options.${option}.definitionsWithLocations;
            legacy = selected != [ ] && all (def: def.file == toString ./legacy-mirror-selectors.nix) selected;
          in if legacy then "NGIT_ARCHIVE_${suffix}" else "NGIT_MIRROR_${suffix}";
          nonempty = entries: entries != [ ];
        in {
          ${key "mirrorAll" "ALL" id} = boolToString config.mirrorAll;
          ${key "mirrorWhitelist" "WHITELIST" nonempty} = concatStringsSep "," config.mirrorWhitelist;
          ${key "mirrorGraspServices" "GRASP_SERVICES" nonempty} = concatStringsSep "," config.mirrorGraspServices;
        };
      };

      mirrorAll = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Enable GRASP-05 mirror mode: accept all repository announcements.
          WARNING: Storage and bandwidth risk.
        '';
      };

      mirrorWhitelist = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "npub1alice..." "npub1bob.../linux" "bitcoin-core" ];
        description = ''
          GRASP-05 mirror whitelist entries.
          Formats: <npub>, <npub>/<identifier>, <identifier>
        '';
      };

      mirrorGraspServices = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "git.example.com" "git.nostr.dev" ];
        description = ''
          Source GRASP server domains for GRASP-05 mirroring.
          Mirrors all repositories from the specified GRASP server domains.
          Must be bare domains only (e.g., git.example.com, NOT wss://git.example.com).
          Mutually exclusive with mirrorAll and mirrorWhitelist.
          Select mirrorMode to enable mirroring.
        '';
      };

      mirrorMode = mkOption {
        type = types.nullOr (types.enum [ "off" "only" "alongside" ]);
        default = null;
        description = ''
          Use "only" for a dedicated mirror or "alongside" to keep hosting listed repositories.
          With no selection the default is "off". A new selection requires an explicit mode.
          A selection configured entirely with deprecated archive options keeps its old default of "only".
          With no selection the relay uses ordinary hosting. Explicit "only" requires a selection.
        '';
      };

      grasp06Enable = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Enable the GRASP-06 contributor PR submission endpoint at
          /prs/<npub>/<identifier>.git.

          When enabled, the relay exposes an unauthenticated PR submission
          endpoint that accepts pushes of refs/nostr/<event-id> from any
          contributor. Security relies on the signed PR/PR-Update events the
          refs reference, not on HTTP-level auth.

          When disabled (default), /prs/* returns 404 and event acceptance is
          unchanged.

          See: https://gitworkshop.dev/danconwaydev.com/grasp/tree/master/06.md
        '';
      };

      privateMode = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Enable GRASP-08 private-service authentication. All Nostr clients
          must authenticate with NIP-42 and all standard Git Smart HTTP
          requests must carry a repository-scoped NIP-98 credential.
          Cannot be combined with grasp06Enable.
        '';
      };

      privateMembers = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "npub1alice..." "npub1bob..." ];
        description = ''
          Permanently configured GRASP-08 service members. The effective
          whitelist also includes NIP-11 owners of relays referenced by
          accepted repository announcements. At least one valid configured
          npub is required when privateMode is enabled; malformed entries make
          the service fail at startup.
        '';
      };

      privatePublicOrigin = mkOption {
        type = types.str;
        default = "";
        example = "https://private.example";
        description = "Canonical external origin used by private Git NIP-98 credentials.";
      };

      repositoryWhitelist = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "npub1alice..." "npub1bob.../linux" "bitcoin-core" ];
        description = ''
          Repository whitelist for GRASP-01 acceptance.
          Announcements must BOTH list our service AND match this whitelist.
          Formats: <npub>, <npub>/<identifier>, <identifier>
          Use mirrorMode = "alongside" when combining this hosting whitelist with mirroring.
          When set, NIP-11 curation field indicates curated repository acceptance
        '';
      };

      deletionRequestDisrespector = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Ignore NIP-09 deletion requests and NIP-62 request-to-vanish events
          and act as an archival server.

          When enabled, incoming NIP-09 (kind 5) deletion requests and NIP-62
          request-to-vanish events are stored but NOT acted upon: their targets
          remain fully accessible. This preserves content and prevents
          "left-pad" scenarios. NIP-11 supported_nips will NOT advertise NIP-09
          (deletion) or NIP-62 (request to vanish).

          This ONLY affects NIP-09 and NIP-62 user-initiated requests. It does
          NOT prevent blacklist-triggered deletions (operator moderation).

          When disabled (default), both request types are honoured and NIP-09
          and NIP-62 are advertised in NIP-11.

          See: docs/explanation/repository-lifecycle.md
        '';
      };

      repositoryBlacklist = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "npub1spam..." "npub1alice.../bad-repo" "malware" ];
        description = ''
          Repository blacklist for blocking specific repositories/pubkeys/identifiers.
          Blacklist takes precedence over ALL whitelists (mirror and repository).
          Formats: <npub>, <npub>/<identifier>, <identifier>
          Blacklisted repos are rejected with specific reasons (npub/identifier/both).
          Does not affect NIP-11 curation field (operational, not curation policy).
        '';
      };

      blacklistAutoRestore = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Automatically restore repositories deleted by blacklist parity on
          startup when they are no longer blacklisted and still within the
          holding retention window.
        '';
      };

      eventBlacklist = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "npub1spam..." "npub1abuser..." ];
        description = ''
          Event blacklist for blocking all events from specific authors (npubs).
          Takes precedence over ALL other validation (checked first).
          ALL events from these authors are rejected from relay storage and purgatory.
          Applies to announcements, state events, PRs, and all other event types.
          Does not affect NIP-11 metadata (operational, not curation policy).
        '';
      };

      maxConnections = mkOption {
        type = types.nullOr types.int;
        default = null;
        description =
          "Maximum total connections to the relay (default: unlimited, defers to OS/infrastructure limits)";
      };

      relayMaxSubscriptions = mkOption {
        type = types.ints.positive;
        default = 500;
        description = "Maximum active REQ subscriptions per WebSocket connection";
      };
      relayMaxEventSizeBytes = mkOption {
        type = types.ints.positive;
        default = 192 * 1024;
        description = "Maximum serialized event size in bytes";
      };
      relayFilterLimit = mkOption {
        type = types.ints.positive;
        default = 500;
        description = "Per-filter result cap, including when limit is omitted";
      };
      gitHttpMaxBodyBytes = mkOption {
        type = types.ints.positive;
        default = 512 * 1024 * 1024;
        description = ''
          Maximum git smart-HTTP request body in bytes, applied to both the raw
          (compressed) body and, for Content-Encoding: gzip, the decompressed
          body. Oversized bodies are rejected with HTTP 413 before being
          buffered in memory, bounding push memory use against gzip bombs.
        '';
      };

      user = mkOption {
        type = types.str;
        default = "ngit-grasp-${name}";
        description = "User account under which this instance runs";
      };

      group = mkOption {
        type = types.str;
        default = "ngit-grasp";
        description = "Group under which this instance runs";
      };
    };
  };

  # Create systemd setup service to ensure directories exist before main service
  # This runs without namespace restrictions so it can create directories
  # that ReadWritePaths needs to exist before namespace setup
  mkSetupService = name: cfg: {
    description = "Create data directories for ngit-grasp (${name})";
    before = [ "ngit-grasp-${name}.service" ];
    requiredBy = [ "ngit-grasp-${name}.service" ];

    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      ExecStart =
        "${pkgs.bash}/bin/bash -c '${pkgs.coreutils}/bin/mkdir -p \"${cfg.dataDir}/git\" \"${cfg.dataDir}/relay\" && ${pkgs.coreutils}/bin/chown -R ${cfg.user}:${cfg.group} \"${cfg.dataDir}\" && ${pkgs.coreutils}/bin/chmod 750 \"${cfg.dataDir}\" \"${cfg.dataDir}/git\" \"${cfg.dataDir}/relay\"'";
    };
  };

  # Create systemd service config for an instance
  mkService = name: cfg:
  let
    loadCredentials = optional (cfg.relayOwnerNsecFile != null)
      "${relayOwnerNsecCredential}:${toString cfg.relayOwnerNsecFile}"
      ++ optional (cfg.blossomKeeperNsecFile != null)
        "blossom_keeper_nsec:${cfg.blossomKeeperNsecFile}";
  in {
    description = "ngit-grasp GRASP relay (${name})";
    after = [ "network.target" "ngit-grasp-${name}-setup.service" ];
    requires = [ "ngit-grasp-${name}-setup.service" ];
    wantedBy = [ "multi-user.target" ];

    environment = cfg.mirrorSelectorEnvironment // {
      NGIT_BLOSSOM_PROXY_MAX_BODY_BYTES = toString cfg.blossomProxyMaxBodyBytes;
      NGIT_BLOSSOM_PROXY_CONCURRENCY = toString cfg.blossomProxyConcurrency;
      NGIT_BLOSSOM_PROXY_TIMEOUT_SECS = toString cfg.blossomProxyTimeoutSecs;
      NGIT_BLOSSOM_ENABLED = boolToString cfg.blossomEnabled;
      NGIT_BLOSSOM_RELEASE_STRAYS = boolToString cfg.blossomReleaseStrays;
      NGIT_BLOSSOM_SERVER_HASH_SHORT_CIRCUIT = boolToString cfg.blossomServerHashShortCircuit;
      NGIT_BLOSSOM_SERVER_MIRROR = boolToString cfg.blossomServerMirror;
      NGIT_BLOSSOM_SERVER_LIST = boolToString cfg.blossomServerList;
      NGIT_BLOSSOM_TOTAL_MEMBER_BYTES = toString cfg.blossomTotalMemberBytes;
      NGIT_BLOSSOM_TOTAL_NON_MEMBER_BYTES = toString cfg.blossomTotalNonMemberBytes;
      NGIT_BLOSSOM_HISTORY_RETENTION_SECS = toString cfg.blossomHistoryRetentionSecs;
      NGIT_BLOSSOM_SERVER_CONCURRENCY = toString cfg.blossomServerConcurrency;
      NGIT_BLOSSOM_SERVER_PER_MINUTE = toString cfg.blossomServerPerMinute;
      NGIT_BLOSSOM_SOURCE_HOST_CONCURRENCY = toString cfg.blossomSourceHostConcurrency;
      NGIT_BLOSSOM_SOURCE_HOST_PER_MINUTE = toString cfg.blossomSourceHostPerMinute;
      NGIT_BLOSSOM_SOURCE_CONCURRENCY_TOTAL = toString cfg.blossomSourceConcurrencyTotal;
      NGIT_BLOSSOM_SOURCE_MIN_KIB_PER_MINUTE = toString cfg.blossomSourceMinKibPerMinute;
      NGIT_BLOSSOM_TICK_INTERVAL_SECS = toString cfg.blossomTickIntervalSecs;
      NGIT_BLOSSOM_SWEEP_BATCH = toString cfg.blossomSweepBatch;
      NGIT_BLOSSOM_RECONCILE_INTERVAL_SECS = toString cfg.blossomReconcileIntervalSecs;
      NGIT_BLOSSOM_VERIFY_INTERVAL_SECS = toString cfg.blossomVerifyIntervalSecs;
      NGIT_BLOSSOM_VERIFY_SAMPLE = toString cfg.blossomVerifySample;
      NGIT_BLOSSOM_STRAY_GRACE_SECS = toString cfg.blossomStrayGraceSecs;
      NGIT_BLOSSOM_AUTH_LIFETIME_SECS = toString cfg.blossomAuthLifetimeSecs;
      NGIT_BLOSSOM_RETAIN_MAX_ATTEMPTS = toString cfg.blossomRetainMaxAttempts;
      NGIT_BLOSSOM_SERVER_PROBE = cfg.blossomServerProbe;
      NGIT_BLOSSOM_SERVER_EXTERNAL = boolToString cfg.blossomServerExternal;
      NGIT_BLOSSOM_SERVER_CONCURRENCY_MAX = toString cfg.blossomServerConcurrencyMax;
      NGIT_BLOSSOM_REFUSED_RETRY_MIN_SECS = toString cfg.blossomRefusedRetryMinSecs;
      NGIT_BLOSSOM_BACKFILL_EVENTS_PER_TICK = toString cfg.blossomBackfillEventsPerTick;
      NGIT_BLOSSOM_BACKFILL_RETAINS_PER_MINUTE = toString cfg.blossomBackfillRetainsPerMinute;
      NGIT_BLOSSOM_BACKFILL_BYTES_PER_HOUR = toString cfg.blossomBackfillBytesPerHour;
      NGIT_BLOSSOM_SYNC_ALL = boolToString cfg.blossomSyncAll;
      NGIT_BLOSSOM_SYNC_WHITELIST = concatStringsSep "," cfg.blossomSyncWhitelist;
      NGIT_DOMAIN = cfg.domain;
      NGIT_BASE_PATH = cfg.basePath;
      NGIT_BIND_ADDRESS = "${cfg.bindAddress}:${toString cfg.port}";
      NGIT_GIT_DATA_PATH = "${cfg.dataDir}/git";
      NGIT_RELAY_DATA_PATH = "${cfg.dataDir}/relay";
      NGIT_RELAY_DESCRIPTION = cfg.relayDescription;
      NGIT_DATABASE_BACKEND = cfg.databaseBackend;
      NGIT_METRICS_CONNECTION_PER_IP_ABUSE_THRESHOLD =
        toString cfg.metricsConnectionPerIpAbuseThreshold;
      NGIT_METRICS_TOP_N_REPOS = toString cfg.metricsTopNRepos;
      NGIT_SYNC_MAX_BACKOFF_SECS = toString cfg.syncMaxBackoffSecs;
      NGIT_SYNC_PLUS_ENABLED = if cfg.syncPlusEnabled then "true" else "false";
      NGIT_SYNC_RECURSIVE_DESCENDANT_LIMIT =
        toString cfg.syncRecursiveDescendantLimit;
      NGIT_SYNC_DISCONNECT_CHECK_INTERVAL_SECS =
        toString cfg.syncDisconnectCheckIntervalSecs;
      NGIT_SYNC_BASE_BACKOFF_SECS = toString cfg.syncBaseBackoffSecs;
      NGIT_REJECTED_HOT_CACHE_DURATION_SECS =
        toString cfg.rejectedHotCacheDurationSecs;
      NGIT_REJECTED_COLD_INDEX_EXPIRY_SECS =
        toString cfg.rejectedColdIndexExpirySecs;
      NGIT_NAUGHTY_LIST_EXPIRATION_HOURS =
        toString cfg.naughtyListExpirationHours;
      NGIT_HOLDING_RETENTION_SECS = toString cfg.holdingRetentionSecs;
      NGIT_HOLDING_CLEANUP_INTERVAL_SECS =
        toString cfg.holdingCleanupIntervalSecs;
      NGIT_DELETION_REQUEST_RETENTION_UNUSED_SERVED_SECS =
        toString cfg.deletionRequestRetention.unusedServedSecs;
      NGIT_DELETION_REQUEST_RETENTION_UNUSED_UNSERVED_GATING_ADDITIONAL_SECS =
        toString cfg.deletionRequestRetention.unusedUnservedGatingAdditionalSecs;
      NGIT_DELETION_REQUEST_RETENTION_USED_SERVED_AFTER_LAST_USED_SECS =
        toString cfg.deletionRequestRetention.usedServedAfterLastUsedSecs;
      NGIT_DELETION_REQUEST_RETENTION_USED_UNSERVED_GATING_ADDITIONAL_SECS =
        toString cfg.deletionRequestRetention.usedUnservedGatingAdditionalSecs;
      NGIT_REPOSITORY_WHITELIST = concatStringsSep "," cfg.repositoryWhitelist;
      NGIT_REPOSITORY_BLACKLIST = concatStringsSep "," cfg.repositoryBlacklist;
      NGIT_BLACKLIST_AUTO_RESTORE =
        if cfg.blacklistAutoRestore then "true" else "false";
      NGIT_EVENT_BLACKLIST = concatStringsSep "," cfg.eventBlacklist;
      NGIT_LOG_LEVEL = cfg.logLevel;
      NGIT_GRASP06_ENABLE = if cfg.grasp06Enable then "true" else "false";
      NGIT_PRIVATE_MODE = if cfg.privateMode then "true" else "false";
      NGIT_PRIVATE_MEMBERS = concatStringsSep "," cfg.privateMembers;
      NGIT_PRIVATE_PUBLIC_ORIGIN = cfg.privatePublicOrigin;
      NGIT_DELETION_REQUEST_DISRESPECTOR =
        if cfg.deletionRequestDisrespector then "true" else "false";
      NGIT_RELAY_MAX_SUBSCRIPTIONS = toString cfg.relayMaxSubscriptions;
      NGIT_RELAY_MAX_EVENT_SIZE_BYTES = toString cfg.relayMaxEventSizeBytes;
      NGIT_RELAY_FILTER_LIMIT = toString cfg.relayFilterLimit;
      NGIT_GIT_HTTP_MAX_BODY_BYTES = toString cfg.gitHttpMaxBodyBytes;
      NGIT_USER_INDEX_RELAYS = concatStringsSep "," cfg.userIndexRelays;
      NGIT_SYNC_PLUS_FALLBACK_RELAYS =
        concatStringsSep "," cfg.syncPlusFallbackRelays;
    } // optionalAttrs (cfg.blossomProxyUrl != null) {
      NGIT_BLOSSOM_PROXY_URL = cfg.blossomProxyUrl;
    } // optionalAttrs (cfg.blossomPublicUrl != null) {
      NGIT_BLOSSOM_PUBLIC_URL = cfg.blossomPublicUrl;
    } // optionalAttrs (cfg.blossomServerUrl != null) {
      NGIT_BLOSSOM_SERVER_URL = cfg.blossomServerUrl;
    } // optionalAttrs (cfg.blossomAuthServer != null) {
      NGIT_BLOSSOM_AUTH_SERVER = cfg.blossomAuthServer;
    } // optionalAttrs (cfg.blossomPolicyFile != null) {
      NGIT_BLOSSOM_POLICY_FILE = cfg.blossomPolicyFile;
    } // optionalAttrs (cfg.blossomBudgetFile != null) {
      NGIT_BLOSSOM_BUDGET_FILE = cfg.blossomBudgetFile;
    } // optionalAttrs (cfg.maxConnections != null) {
      NGIT_MAX_CONNECTIONS = toString cfg.maxConnections;
    } // optionalAttrs (cfg.trustedProxyCidrs != [ ]) {
      NGIT_TRUSTED_PROXY_CIDRS = concatStringsSep "," cfg.trustedProxyCidrs;
    } // optionalAttrs (cfg.startupIntegrityIdentifiers != [ ]) {
      NGIT_STARTUP_INTEGRITY_IDENTIFIERS =
        concatStringsSep "," cfg.startupIntegrityIdentifiers;
    } // optionalAttrs (cfg.relayName != null) {
      NGIT_RELAY_NAME = cfg.relayName;
    } // optionalAttrs (cfg.mirrorMode != null) {
      NGIT_MIRROR_MODE = cfg.mirrorMode;
    } // optionalAttrs cfg.metricsEnabled { NGIT_METRICS_ENABLED = "true"; }
      // optionalAttrs (cfg.syncBootstrapRelayUrl != null) {
        NGIT_SYNC_BOOTSTRAP_RELAY_URL = cfg.syncBootstrapRelayUrl;
      } // optionalAttrs cfg.syncDisableNegentropy {
        NGIT_SYNC_DISABLE_NEGENTROPY = "true";
      } // optionalAttrs cfg.syncAllowNonGlobalTargets {
        NGIT_SYNC_ALLOW_NON_GLOBAL_TARGETS = "true";
      } // optionalAttrs
      (cfg.relayOwnerNsec != null && cfg.relayOwnerNsecFile == null) {
        # Only set inline nsec if file is not specified
        NGIT_RELAY_OWNER_NSEC = cfg.relayOwnerNsec;
      };

    serviceConfig = {
      Type = "simple";
      User = cfg.user;
      Group = cfg.group;

      # Working directory where .relay-owner.nsec will be created if needed
      WorkingDirectory = cfg.dataDir;

      # Directory creation is handled by ngit-grasp-${name}-setup.service
      # which runs before this service and creates dataDir with proper ownership

      # Add git, openssh, and coreutils to PATH for purgatory sync operations
      Environment =
        "PATH=${pkgs.git}/bin:${pkgs.openssh}/bin:${pkgs.coreutils}/bin";

      # The binary reads systemd credentials and environment configuration
      # itself, keeping relay-owner secrets out of process arguments.
      ExecStart = "${ngit-grasp}/bin/ngit-grasp";

      # Restart policy
      Restart = "always";
      RestartSec = "10s";
      UMask = "0077";

      # Hardening
      NoNewPrivileges = true;
      PrivateTmp = true;
      ProtectSystem = "strict";
      ProtectHome = true;
      ReadWritePaths = [ cfg.dataDir ];

      # Additional hardening
      ProtectKernelTunables = true;
      ProtectKernelModules = true;
      ProtectControlGroups = true;
      RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" ];
      RestrictNamespaces = true;
      LockPersonality = true;
      RestrictRealtime = true;
      RestrictSUIDSGID = true;
      PrivateDevices = true;

      # Capabilities
      CapabilityBoundingSet = "";
      AmbientCapabilities = "";

      # System call filtering
      SystemCallFilter = [ "@system-service" "~@privileged" "~@resources" ];
      SystemCallErrorNumber = "EPERM";
    } // optionalAttrs (loadCredentials != [ ]) {
      LoadCredential = loadCredentials;
    };

    # Directory creation handled by both ExecStartPre (above) and tmpfiles (below)
    # ExecStartPre ensures directories exist at service start time
    # tmpfiles provides boot-time setup and consistency
  };

  enabledInstances =
    filterAttrs (_: cfg: cfg.enable) config.services.ngit-grasp;

in {
  options.services.ngit-grasp = mkOption {
    type = types.attrsOf (types.submodule instanceOptions);
    default = { };
    description = ''
      ngit-grasp GRASP relay instances.

      Multiple instances can be configured with different domains and ports.
      Each instance runs as a separate systemd service.
    '';
    example = literalExpression ''
      {
        production = {
          enable = true;
          domain = "ngit.example.com";
          port = 8082;
          dataDir = "/persistent/ngit-production";
        };
        
        testing = {
          enable = true;
          domain = "ngit-test.example.com";
          port = 8083;
          dataDir = "/persistent/ngit-testing";
        };
      }
    '';
  };

  config = mkIf (enabledInstances != { }) {
    warnings = concatLists (mapAttrsToList (_: cfg: cfg.warnings) config.services.ngit-grasp);

    # Create users for all enabled instances
    users.users = mapAttrs' (name: cfg:
      nameValuePair cfg.user {
        isSystemUser = true;
        group = cfg.group;
        description = "ngit-grasp service user (${name})";
        home = cfg.dataDir;
      }) enabledInstances;

    # Create shared group (all instances use the same group by default)
    users.groups.ngit-grasp = { };

    # Create systemd services for all enabled instances
    # Each instance has a setup service (creates directories) and main service
    systemd.services = (mapAttrs'
      (name: cfg: nameValuePair "ngit-grasp-${name}" (mkService name cfg))
      enabledInstances) // (mapAttrs' (name: cfg:
        nameValuePair "ngit-grasp-${name}-setup" (mkSetupService name cfg))
        enabledInstances);

    # Create data directories with proper ownership using tmpfiles
    # This runs as root before the service starts
    # Note: Parent directories are created with root:root ownership (mode 0755)
    # to ensure the path exists, while dataDir itself gets proper service ownership
    systemd.tmpfiles.rules = flatten (mapAttrsToList (name: cfg: [
      # Create parent directories if they don't exist (root-owned, standard perms)
      "d ${dirOf cfg.dataDir} 0755 root root -"
      # Create service-owned directories
      "d ${cfg.dataDir} 0750 ${cfg.user} ${cfg.group} -"
      "d ${cfg.dataDir}/git 0750 ${cfg.user} ${cfg.group} -"
      "d ${cfg.dataDir}/relay 0750 ${cfg.user} ${cfg.group} -"
    ]) enabledInstances);
  };
}
