# compose watch

`fdock compose watch` keeps running service containers in step with source
files on the host, following each service's `develop.watch` rules (the
Compose Specification's `develop` section). Edits are copied into the
containers, or trigger a restart, a command, or an image rebuild, without a
manual `compose up` cycle.

```sh
fdock compose watch [--no-up] [--prune=true|false] [--quiet] [SERVICE...]
fdock compose up --watch [SERVICE...]        # same, with the services' logs
```

- `watch` first creates and starts the selected services and their
  dependencies (like `up -d`; `--no-up` skips this), then watches until it is
  interrupted (Ctrl-C/SIGTERM). Containers keep running afterwards.
- `up --watch` (`-w`) is `up` in the foreground with the logs attached, plus
  watching. It cannot be combined with `--detach`, `--wait` or `--no-start`.
- With no `SERVICE`, every active service with `develop.watch` rules is
  watched. A selection where no service has rules fails with
  `none of the selected services is configured for watch, consider setting a 'develop' section`.

## Rules

```yaml
services:
  web:
    build: .
    develop:
      watch:
        - action: sync           # copy changes into the container
          path: ./src            # host path, relative to the project directory
          target: /app/src       # container path (relative = relative to /)
          initial_sync: true     # also copy differing files when watch starts
          ignore: [node_modules/]  # .dockerignore syntax, relative to path
          include: ["*.js"]      # optional: only these files
        - action: sync+restart   # copy, then restart the service's containers
          path: ./nginx.conf
          target: /etc/nginx/conf.d/default.conf
        - action: sync+exec      # copy, then run a command in each container
          path: ./templates
          target: /app/templates
          exec:
            command: app reload  # string (shell-split) or list
            user: "1000"         # optional; also working_dir, privileged, environment
        - action: restart        # restart only
          path: ./config
        - action: rebuild        # build the image and recreate the containers
          path: package.json
```

All rules are checked before anything is created or started; an invalid rule
fails the command and names the service and rule index:
unknown `action`, missing `path`, a `path` that does not exist, a sync action
without `target`, `rebuild` on a service without `build`, `sync+exec`
without `exec.command`, or `exec` on another action.

Changes are never taken from:
- paths matched by the rule's `ignore` (or not matched by `include`);
- paths excluded by the service's build-context `.dockerignore`
  (`<Dockerfile>.dockerignore` first), for services with `build`;
- `.git` directories and editor scratch files (`*.swp`, `*.swx`, `*.swo`,
  `*~`, `.#*`, `#*#`, `4913`, `*___jb_tmp___`, `*___jb_old___`, `.DS_Store`).

Ignored directories are not watched at all, so large trees such as
`node_modules` cost nothing.

## What a change does

Changes are collected until the watched tree has been quiet for 500 ms
(at most 10 s), then handled per service:

| Action | Effect on each running container of the service |
| - | - |
| `sync` | Changed files and new directories are copied to `target`; files deleted on the host are deleted in the container. Files are written to a temporary name and renamed, so the application never reads a half-written file (a single-file bind mount is rewritten in place). Mode and owner follow the host file. |
| `sync+restart` | as `sync`, then the container is restarted |
| `sync+exec` | as `sync`, then `exec.command` runs; its output is shown prefixed with the container name and a non-zero exit is reported |
| `restart` | the container is restarted |
| `rebuild` | the service image is built; containers are recreated from it (keeping the current replica count) and started; with `--prune` (default) the image it replaced is removed if it is no longer tagged or used |

If a batch hits a `rebuild` rule of a service, its other rules are skipped for
that batch: the new image contains the changes.

## Failures and recovery

The watch keeps running after every failure below; each is reported on
stdout with `WARN`.

| Situation | Behavior |
| - | - |
| A file cannot be written or removed in a container | reported per file and retried every 2 s; after 3 failed attempts the change is dropped (`giving up ...; save it again to retry`) |
| The service has no running container | `service "web" has no running container: N change(s) not applied`. Start it and save again (or restart `watch` with `initial_sync`) |
| The image build fails | `failed to rebuild service "web": ...`; the existing containers keep running the previous image. Fix the error and save a file to retry |
| Recreating the containers fails | reported; run `compose up` to repair |
| `sync+exec` command fails or exits non-zero | reported with the exit code |
| The kernel drops file events (inotify overflow) | every watched path is resynced |

Configuration errors stop the command before anything is started (exit 1).

## Watching backends

fdock uses inotify. It polls (every 500 ms; `Watch enabled (polling for
changes)`) when a watched path is on FUSE (including virtiofs, which is how
the macOS VM sees the shared home directory), NFS, 9p or SMB — inotify does
not report changes made on the other side of those — when inotify cannot be
used (for example `fs.inotify.max_user_watches` is exhausted), or when
`FDOCK_WATCH_POLL=1` is set.

## Limits

- Changes to the compose file itself are not picked up; restart `watch`.
- A directory sync copies and deletes what changed; it does not delete files
  that exist only in the container.
- Only running containers of the service are synced; one-off (`compose run`)
  containers are not.
- `watch` exits on SIGINT/SIGTERM without stopping containers. A sync
  interrupted mid-way leaves at most one temporary `.fdock-sync-*` file,
  replaced by the next sync of that file.
- The polling backend has been verified on Linux with `FDOCK_WATCH_POLL=1`;
  on macOS (virtiofs) it is selected automatically but has not been
  exercised end to end.

## Verification

- `cargo test watch::` — rule validation, ignore/include/.dockerignore
  matching, sync of files, directories, symlinks and deletions (including a
  container-side symlink that must not be followed), both watcher backends.
- `tests/e2e_compose_watch.sh` (root, cgroup v2, `alpine` image; run in CI) —
  every action against real containers, initial sync, ignore rules, rebuild
  with pruning, failed rebuild and recovery, stopped container, failing sync
  with retry and give-up, polling backend, `up --watch` with logs of
  recreated containers, configuration errors with no side effects.

## Turning it off

The feature only acts while `compose watch` / `up --watch` runs; stop the
command. It stores no state of its own. Files it synced stay in the
containers until they are recreated (`compose up --force-recreate`).
