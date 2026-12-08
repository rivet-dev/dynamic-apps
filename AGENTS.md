# Project references

- Use https://rivet.dev/llms.txt as the canonical documentation index for future RivetKit work.
- App-defined RivetKit actors are a required Dynamic Apps capability. Preserve
  and verify actor deployment, state, actions, events, callbacks, and direct
  HTTP serving end to end whenever the serving runtime changes.
- After merging changes to `docs/` or `examples/` into `main`, publish them to rivet.dev by following `SYNCING_PRODUCT_DOCS.md` in a checkout of `rivet-dev/website`.

# Design constraints (Rivet v3 rewrite)

The rewrite moves Dynamic Apps into Rivet Services. Hold to these; change one
only with Nathan's sign-off.

1. **Lives in Rivet Services.** This repo publishes a Rust crate that exports
   `register(&mut Registry)` for its actors and a router for its HTTP routes,
   and Services imports it as a dependency, the same way it imports
   `rivet-durable-streams`. The JS SDK is thin: actions on the app's actor,
   plus `fetch` and `logs`.
2. **Vanilla RivetKit apps run unmodified,** in plain Node and in agentOS. An
   app only calls `registry.start()`. How it serves HTTP is its own business.
3. **One Rivet namespace per app,** owned by one `dynamicApps.app` actor.
4. **Actors run on stateful VMs:** the existing hosted `agentOS` actor in
   Services, with the envoy on.
5. **HTTP runs on stateless VMs** cached in memory in each Services process,
   with the envoy off (`RIVET_RUN_ENVOY=0`) and no gateway or actor in the
   path. Services resolves the app's active release. The stateless VM API is
   generic agentOS (it takes the full VM config on every call), not specific to
   Dynamic Apps.
6. **Scale to zero by default.** A node's process exits by itself once it has
   run no actor for a minute, through RivetKit's experimental idle exit
   (`RIVET_EXPERIMENTAL_ENVOY_IDLE_EXIT_MS`), and Services drops its VM.
7. **Scaling up is blocking, from zero, onto one node per app** (Nathan,
   Dec 7, 2026). An actor that finds no node makes the Engine call the pool's
   `scale_up` endpoint, as on `max/v3`, and the actor's request waits.
   Services boots the app's one node VM and answers once it has connected.
   Never poll actor counts. The multi-node design (an actor maximum per node,
   a desired node count, a drain list) is shelved on the bookmark
   `dynamic-apps-multinode`. Experimental scale-out (Dec 8, 2026): a node
   that reaches the pool's actor hint makes the Engine send a load request
   to the same endpoint, and Services boots one more node VM in the
   background, up to a few per app. The hint is not a limit, and no actor
   waits for the new node.
8. **Releases are immutable,** built in Services inside an agentOS VM.
   Promotion reuses the built package.
9. **Releases are kept in an S3 bucket, temporarily,** until the Files API
   ships: one object per built package, named by its digest. Services signs
   the URL a VM downloads its release from, so the bucket stays private. Name
   everything about it temp. Development and tests use a local S3 server.
10. **Services shuts down gracefully,** sending SIGTERM to every VM. It sets
    `RIVET_ENVOY_KEY` to the VM's ID, so the Engine's node list maps to VMs.
    Each node gets one 24 h token and is replaced at 23 h (projected
    credentials later).
11. **Auth:** the caller's code guards HTTP in front of `apps.fetch`; browsers
    reach actors with scoped per-actor JWTs.
12. **Logs** go to a TEMP `dynamicApps.logs` actor in batches, a single point
    of failure; agentOS rate-limits each VM's logs on the sender side.
13. **No host functions.** Dynamic Apps doesn't expose them.
14. **Process:** the Engine is `max/v3` unchanged. RivetKit changes go on a
    local stack above it (bookmark `tmp/dynamic-apps-single-node`), one
    revision each, never merged. Services and agentOS work starts from
    `main`. The rewrite deletes the old Dynamic Apps code first.

# Limitations we accept

Document these for users when the rewrite ships.

1. **No secrets.** App environment values are plain and can be read back.
2. **No host functions.** App code can't call back into the caller's server.
3. **A few nodes per app.** An app's actors share the memory of the node
   they run on, and nothing caps how many a node takes. More nodes come
   under load, by actor count only (experimental).
4. **Stateless HTTP VMs keep no state.** Module-level state isn't shared and
   idle VMs are evicted. Fine for plain HTTP and SSE.
5. **HTTP takes one more hop:** the caller's server to Services.
6. **HTTP handlers that call actors cross two VMs:** the stateless one, then
   the node through the gateway. Clients that connect to actors directly don't.
7. **Cold starts.** The first actor call to a cold app waits for a node to
   boot; the first HTTP request to each Services process for a release boots a
   stateless VM. A machine that has not run a release before downloads its
   package first.
8. **Nodes that can't start actors aren't detected,** the same as plain
   RivetKit.
9. **Redeploying Services moves every app's actors,** gracefully.
10. **Per-VM CPU limits are unconfirmed.**
11. **Logs are best effort.** One TEMP actor per app holds a capped window, and
    agentOS drops lines past each VM's rate limit.

# Later (not in the MVP)

- **Static assets.** Declare them with `deploy({ source, assets: { directory,
  notFound, appFirst } })`, keep them out of the `.aospkg`, upload by content
  hash, and serve them from the Files API before the VM. Until then assets ride
  in the package and the stateless VM serves them.
- **Projected credentials** for node tokens: rotate short tokens in a file
  and bind each to its envoy key, instead of one 24 h token per node.
- **Host functions:** let app code call back into the caller's server, as
  today's Dynamic Apps does through `setDynamicAppsVmOptions({ hostFunctions })`.
  Waits on the agentOS managed VM API serving host functions over a WebSocket.

# Before shipping

- **Move releases to the Files API.** The S3 bucket is temporary: one bucket
  and one set of credentials for every app, signed download URLs that work for
  two days, and nothing deletes a package. Don't ship it.
- **The first package download on a new machine.** With an empty package
  cache, the first VM downloads the agentOS default packages and then the
  app's release, which takes seconds. Options: fill the cache when Services
  starts or when its image is built, and serve the default packages from
  Services instead of `releases.rivet.dev`.
