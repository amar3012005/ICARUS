#!/usr/bin/env bash
# ICARUS installer — curl -fsSL https://raw.githubusercontent.com/singulancelabs/ICARUS/main/install.sh | bash
#
# Installs ICARUS (the .amr memory filesystem) locally. On a platform with a prebuilt release
# binary, this downloads ONE self-contained executable (Rust engine + Node runtime bundled via
# `bun build --compile`) and runs it directly — no git, no Node.js, no Rust/cargo required on
# the target machine at all. On any other platform it falls back to the original source-build
# path (needs git + Node >=18, auto-installs Rust via rustup if missing).
# Idempotent — safe to re-run.
#
# One name, on purpose: the product is ICARUS end to end — the command you type, the install
# dir, the env vars below. "mneme" only remains as an internal engine/crate name under the hood
# (crate/mneme-node etc.) — nothing a user runs or configures should say it.
set -euo pipefail

REPO="${ICARUS_REPO:-https://github.com/singulancelabs/ICARUS}"
BRANCH="${ICARUS_BRANCH:-main}"
RELEASE_TAG="${ICARUS_RELEASE_TAG:-latest}"
HOME_DIR="${ICARUS_HOME:-$HOME/.icarus}"
SRC_DIR="$HOME_DIR/src"
ROOT="$SRC_DIR" # dir containing crate/ — set by fetch_src (monorepo: $SRC_DIR/mneme, standalone: $SRC_DIR)
DATA_DIR="$HOME_DIR/data"
BIN_DIR="$HOME_DIR/bin"
USED_BINARY=0 # 1 once the prebuilt-binary path succeeds — later steps skip the source build
# The memory filesystem is the public default.  A profile is a product choice, not an implicit
# consequence of registering an MCP server: harness governance and local knowledge-space
# services have different operational costs and must be selected explicitly.
INSTALL_PROFILE="${ICARUS_INSTALL_PROFILE:-memory}"

# Truecolor ANSI matching the Node CLI's theme.js — ported from the same grok-build GrokNight
# palette (crates/codegen/xai-grok-pager-render/src/theme/groknight.rs), so install.sh and every
# `icarus` command afterward share one visual identity instead of drifting onto two color sets.
# Degrades the same way theme.js does: NO_COLOR wins, then a real TTY check (curl|bash's own
# stdout may not be one).
if [ -n "${NO_COLOR:-}" ] || [ ! -t 1 ]; then
  C_ENABLED=0
else
  C_ENABLED=1
fi
rgb() { # rgb R G B text
  if [ "$C_ENABLED" = "1" ]; then printf '\033[38;2;%s;%s;%sm%s\033[0m\n' "$1" "$2" "$3" "$4"
  else printf '%s\n' "$4"; fi
}
info() { rgb 122 162 247 "▸ $1"; }               # accent_system (blue)
ok()   { rgb 158 206 106 "✓ $1"; }               # accent_success (green)
warn() { rgb 224 175 104 "! $1"; }               # command/warning (yellow)
die()  { rgb 247 118 142 "✗ $1"; exit 1; }       # accent_error (red)
dim()  { rgb 108 108 108 "$1"; }                 # comment (muted gray)
step() { printf '\n'; rgb 122 162 247 "◆ $1"; }  # accent_system + diamond, matches icarus setup's steps

# Boxed hero banner — same rounded-border + colored-content structure as the interactive shell's
# own banner (tui.js's heroBox()), so install.sh and `icarus` share one visual identity instead
# of the installer looking like a different product.
#
# Every content string below is pre-padded BY HAND to a fixed 48-visible-column inner width — a
# real bug caught before shipping: an earlier draft used `printf '%-54b'`, but printf's width
# flag counts the RAW bytes of the embedded ANSI escape codes (`\033[38;2;...m`) as part of the
# width, not just the visible characters they color — so the padding came out short and the
# border misaligned. Bash has no reliable, dependency-free way to measure the true display width
# of a string containing both multi-byte box-drawing characters AND ANSI escapes across every
# user's locale, so for this small, fixed, never-changing set of lines, hand-computing the pad
# once (confirmed via a real character count, not guessed) is the honest choice over a printf
# width trick that would silently misalign.
boxline() { # boxline "<content with embedded ANSI color codes, already padded to 48 visible cols>"
  if [ "$C_ENABLED" = "1" ]; then
    printf '\033[38;2;108;108;108m│\033[0m %b \033[38;2;108;108;108m│\033[0m\n' "$1"
  else
    printf '| %s |\n' "$(printf '%b' "$1" | sed 's/\x1b\[[0-9;]*m//g')"
  fi
}
banner() {
  rgb 108 108 108 "◆ SINGULANCE presents"
  if [ "$C_ENABLED" = "1" ]; then
    printf '\033[38;2;108;108;108m╭──────────────────────────────────────────────────╮\033[0m\n'
  else
    printf '+--------------------------------------------------+\n'
  fi
  boxline "                                                "
  boxline "\033[38;2;187;154;247m ██╗ ██████╗ █████╗ ██████╗ ██╗   ██╗███████╗\033[0m   "
  boxline "\033[38;2;187;154;247m ██║██╔════╝██╔══██╗██╔══██╗██║   ██║██╔════╝\033[0m   "
  boxline "\033[38;2;187;154;247m ██║██║     ███████║██████╔╝██║   ██║███████╗\033[0m   "
  boxline "\033[38;2;187;154;247m ██║██║     ██╔══██║██╔══██╗██║   ██║╚════██║\033[0m   "
  boxline "\033[38;2;187;154;247m ██║╚██████╗██║  ██║██║  ██║╚██████╔╝███████║\033[0m   "
  boxline "\033[38;2;187;154;247m ╚═╝ ╚═════╝╚═╝  ╚═╝╚═╝  ╚═╝ ╚═════╝ ╚══════╝\033[0m   "
  boxline "                                                "
  boxline "\033[38;2;108;108;108m memory filesystem for AI agents\033[0m                "
  boxline "\033[38;2;108;108;108m one mmap'd file per tenant, no server\033[0m          "
  boxline "                                                "
  boxline "\033[38;2;108;108;108m ---------------------------------------------- \033[0m"
  boxline "\033[1;38;2;187;154;247m FOUNDER'S NOTE\033[0m                                 "
  boxline "                                                "
  boxline "\033[38;2;108;108;108m I truly wish you achieve great things and\033[0m      "
  boxline "\033[38;2;108;108;108m build cool stuff that your heart desires,\033[0m      "
  boxline "\033[38;2;108;108;108m like Icarus...\033[0m                                 "
  boxline "                                                "
  boxline "\033[1;38;2;122;162;247m - Amar\033[0m                                         "
  boxline "\033[38;2;122;162;247m   CEO & Founder, SINGULANCE\033[0m                    "
  boxline "                                                "
  if [ "$C_ENABLED" = "1" ]; then
    printf '\033[38;2;108;108;108m╰──────────────────────────────────────────────────╯\033[0m\n'
  else
    printf '+--------------------------------------------------+\n'
  fi
}

need() { command -v "$1" >/dev/null 2>&1; }

# ICARUS 0.4.0 ships no native Windows build. Refuse a native Windows shell (Git Bash, MSYS,
# Cygwin) before anything is downloaded, created, moved or compiled. This does not depend on a
# 404 from a mutable `latest` URL, and it runs in the calling shell: a `die` inside a command
# substitution only exits that subshell, which is how an earlier draft went on to a source build.
# WSL reports Linux from uname and is not refused here.
refuse_native_windows() {
  case "$(uname -s 2>/dev/null || true)" in
    MINGW*|MSYS*|CYGWIN*) ;;
    *) case "${OSTYPE:-}" in msys*|cygwin*) ;; *) return 0 ;; esac ;;
  esac
  rgb 247 118 142 "✗ ICARUS 0.4.0 has no native Windows build (Linux and macOS only). Nothing was downloaded, created or changed."
  printf '%s\n' "  On Windows, use WSL and this installer, or install an older release with install.ps1 -ReleaseTag v0.3.98." >&2
  exit 1
}

# curl's built-in meter animates when a response has no Content-Length (including
# redirects and tiny checksum files). Render bytes actually received instead.
download_progress_line() {
  awk -v done="$1" -v total="$2" -v elapsed="$3" -v label="$4" '
    BEGIN {
      speed = elapsed > 0 ? done / elapsed : 0;
      if (total > 0) {
        percent = int(100 * done / total); if (percent > 100) percent = 100;
        filled = int(percent / 5); bar = "";
        for (i = 0; i < 20; i++) bar = bar (i < filled ? "#" : "-");
        divisor = total < 1048576 ? 1024 : 1048576;
        unit = total < 1048576 ? "KiB" : "MiB";
        eta = speed > 0 ? int((total - done) / speed) : 0;
        if (eta < 0) eta = 0;
        etaText = done >= total ? "00:00" : speed > 0 ? sprintf("%02d:%02d", int(eta/60), eta%60) : "--:--";
        printf "  %s %3d%% |%s| %.1f/%.1f %s  %.1f %s/s  ETA %s", label, percent, bar, done/divisor, total/divisor, unit, speed/divisor, unit, etaText;
      } else {
        printf "  %s | %.1f MiB received  %.1f MiB/s  elapsed %ds (total unknown)", label, done/1048576, speed/1048576, elapsed;
      }
    }'
}

download_with_progress() {
  local url="$1" target="$2" label="$3" headers curl_pid started now bytes total result=0
  headers="${target}.headers"
  : > "$headers"
  started=$(date +%s)
  curl -fSL --silent --show-error --dump-header "$headers" "$url" -o "$target" &
  curl_pid=$!
  trap 'kill "$curl_pid" 2>/dev/null || true; wait "$curl_pid" 2>/dev/null || true; rm -f "$headers" "$target"; exit 130' INT TERM
  while kill -0 "$curl_pid" 2>/dev/null; do
    if [ -t 2 ]; then
      bytes=0; [ ! -f "$target" ] || bytes=$(wc -c < "$target" | tr -d ' ')
      # Reset at every HTTP response: redirect lengths are not download lengths.
      total=$(awk 'BEGIN{IGNORECASE=1} /^HTTP\//{status=$2; n=0} tolower($1)=="content-length:"{n=$2} END{gsub("\r","",n); print (status==200 || status==206) ? n+0 : 0}' "$headers")
      now=$(date +%s)
      printf '\r\033[2K%s' "$(download_progress_line "$bytes" "$total" "$((now-started))" "$label")" >&2
    fi
    sleep 0.2
  done
  wait "$curl_pid" || result=$?
  trap - INT TERM
  bytes=0; [ ! -f "$target" ] || bytes=$(wc -c < "$target" | tr -d ' ')
  total=$(awk '/^HTTP\//{status=$2; n=0} tolower($1)=="content-length:"{n=$2} END{gsub("\r","",n); print (status==200 || status==206) ? n+0 : 0}' "$headers")
  now=$(date +%s)
  if [ -t 2 ]; then
    printf '\r\033[2K%s\n' "$(download_progress_line "$bytes" "$total" "$((now-started))" "$label")" >&2
  elif [ "$result" = 0 ]; then
    printf '  %s: downloaded %s bytes\n' "$label" "$bytes" >&2
  fi
  rm -f "$headers"
  return "$result"
}

# --- 0. prebuilt single-binary path (preferred) -----------------------------
# Asset naming: icarus-<os>-<arch>  (e.g. icarus-linux-x64, icarus-darwin-arm64)
binary_asset_name() {
  local os arch
  case "$(uname -s)" in
    Linux)  os="linux" ;;
    Darwin) os="darwin" ;;
    *) return 1 ;; # native Windows never gets here: refuse_native_windows stops the install first
  esac
  case "$(uname -m)" in
    x86_64|amd64) arch="x64" ;;
    arm64|aarch64) arch="arm64" ;;
    *) return 1 ;;
  esac
  echo "icarus-${os}-${arch}"
}

sha256_file() {
  # macOS ships `shasum`; most Linux systems ship `sha256sum`. Do not silently skip verification
  # when one is absent: callers treat an unavailable checksum tool as a binary-install failure.
  if need shasum; then
    shasum -a 256 "$1" | awk '{print $1}'
  elif need sha256sum; then
    sha256sum "$1" | awk '{print $1}'
  else
    return 1
  fi
}

release_asset_checksum() {
  local sidecar="$1" asset="$2"
  # Sidecars are untrusted input until parsed. Require exactly one 64-hex digest whose filename
  # is exactly the requested asset; a digest for another platform must never authorize a binary.
  awk -v wanted="$asset" '
    {
      digest=$1; name=$2; sub(/^\*/, "", name)
      if (length(digest) == 64 && digest ~ /^[0-9A-Fa-f]+$/ && name == wanted) {
        print tolower(digest)
      }
    }
  ' "$sidecar"
}

# A checksum-valid candidate can still encounter a local failure while it is being committed.
# Keep one last-known-good binary and a short-lived handoff file so a power loss cannot turn a
# working installation into a missing command.  These names intentionally live beside the
# target: rename(2) is atomic only within one filesystem.
recover_interrupted_binary_install() {
  local target="$BIN_DIR/icarus" staged="$BIN_DIR/icarus.rollback-tmp" previous="$BIN_DIR/icarus.previous"
  [ -e "$target" ] && return 0

  if [ -e "$staged" ]; then
    warn "recovering the previous CLI after an interrupted install"
    mv "$staged" "$target" || die "could not recover $target from $staged; refusing to continue"
    return 0
  fi
  if [ -e "$previous" ]; then
    warn "recovering the last known-good CLI after an interrupted install"
    mv "$previous" "$target" || die "could not recover $target from $previous; refusing to continue"
  fi
}

commit_verified_binary() {
  local candidate="$1" target="$BIN_DIR/icarus" staged="$BIN_DIR/icarus.rollback-tmp" previous="$BIN_DIR/icarus.previous"

  # Do not overwrite a stale handoff.  If it exists, it is the only recoverable copy of a
  # previously working CLI and must be restored before another update is attempted.
  recover_interrupted_binary_install

  if [ -e "$target" ]; then
    if ! mv "$target" "$staged"; then
      warn "could not stage the current CLI for rollback — keeping the existing install"
      return 1
    fi
  fi

  if ! mv "$candidate" "$target"; then
    warn "could not commit the new CLI — restoring the previous install"
    if [ -e "$staged" ] && ! mv "$staged" "$target"; then
      die "new CLI was not committed and rollback failed; $staged contains the recoverable binary"
    fi
    return 1
  fi

  # The new executable was preflighted before this point.  Retain exactly one known-good
  # predecessor for an operator rollback.  A failure here leaves the new executable working and
  # the staged predecessor intact, which recovery will preserve on the next install attempt.
  if [ -e "$staged" ] && ! mv "$staged" "$previous"; then
    warn "new CLI installed, but its rollback copy could not be finalized at $previous"
  fi
}

try_binary_install() {
  local asset url expected actual matches
  refuse_native_windows
  asset="$(binary_asset_name)" || { warn "no prebuilt binary for $(uname -s)/$(uname -m) — building from source"; return 1; }
  if [ "$RELEASE_TAG" = "latest" ]; then
    url="${REPO}/releases/latest/download/${asset}"
  else
    url="${REPO}/releases/download/${RELEASE_TAG}/${asset}"
  fi
  info "Downloading prebuilt binary ($asset)"
  mkdir -p "$HOME_DIR" "$DATA_DIR" "$BIN_DIR"
  recover_interrupted_binary_install
  if ! download_with_progress "$url" "$BIN_DIR/icarus.tmp" "CLI binary"; then
    warn "prebuilt binary not available at $url — building from source instead"
    rm -f "$BIN_DIR/icarus.tmp"
    return 1
  fi
  if ! download_with_progress "${url}.sha256" "$BIN_DIR/icarus.tmp.sha256" "Checksum"; then
    warn "release checksum unavailable — keeping any existing install and building from source instead"
    rm -f "$BIN_DIR/icarus.tmp" "$BIN_DIR/icarus.tmp.sha256"
    return 1
  fi
  matches="$(release_asset_checksum "$BIN_DIR/icarus.tmp.sha256" "$asset")"
  if [ "$(printf '%s\n' "$matches" | sed '/^$/d' | wc -l | tr -d ' ')" != "1" ]; then
    warn "release checksum is missing or ambiguous for $asset — keeping any existing install and building from source instead"
    rm -f "$BIN_DIR/icarus.tmp" "$BIN_DIR/icarus.tmp.sha256"
    return 1
  fi
  expected="$matches"
  if ! actual="$(sha256_file "$BIN_DIR/icarus.tmp")" || [ "$actual" != "$expected" ]; then
    warn "downloaded binary failed SHA-256 verification — keeping any existing install and building from source instead"
    rm -f "$BIN_DIR/icarus.tmp" "$BIN_DIR/icarus.tmp.sha256"
    return 1
  fi
  rm -f "$BIN_DIR/icarus.tmp.sha256"
  chmod +x "$BIN_DIR/icarus.tmp"
  # Preflight the executable itself, not `icarus status`. Status starts the local runtime and
  # can fail on a perfectly valid fresh install before its data directory is ready. The release
  # contract guarantees `--version`, so this detects an actually incompatible executable
  # without incorrectly falling through to the Node/Rust source-build path.
  if ! "$BIN_DIR/icarus.tmp" --version >/dev/null 2>&1; then
    warn "downloaded binary failed its version preflight — building from source instead"
    rm -f "$BIN_DIR/icarus.tmp"
    return 1
  fi
  if ! commit_verified_binary "$BIN_DIR/icarus.tmp"; then
    rm -f "$BIN_DIR/icarus.tmp"
    return 1
  fi
  ok "Installed CLI → $BIN_DIR/icarus (single binary, no toolchain needed)"
  USED_BINARY=1
  return 0
}

# --- 1. preflight (source-build fallback only) ------------------------------
ensure_toolchain() {
  info "Checking toolchain"
  if ! need git; then die "git is required (install it first)"; fi
  if ! need node; then
    die "Node.js >= 18 is required. Install from https://nodejs.org and re-run."
  fi
  local nodev; nodev="$(node -p 'process.versions.node.split(".")[0]')"
  [ "$nodev" -ge 18 ] || die "Node.js >= 18 required (found $(node -v))"
  if ! need cargo; then
    warn "Rust not found — installing via rustup (needed to build the native addon)"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
    # shellcheck disable=SC1091
    source "$HOME/.cargo/env"
  fi
  ok "git $(git --version | awk '{print $3}'), node $(node -v), cargo $(cargo --version | awk '{print $2}')"
}

# --- 2. fetch source (source-build fallback only) ---------------------------
fetch_src() {
  mkdir -p "$HOME_DIR" "$DATA_DIR" "$BIN_DIR"
  if [ -d "$SRC_DIR/.git" ]; then
    info "Updating source"
    git -C "$SRC_DIR" fetch --depth 1 origin "$BRANCH" -q
    git -C "$SRC_DIR" reset --hard "origin/$BRANCH" -q
  else
    info "Cloning $REPO ($BRANCH)"
    git clone --depth 1 --branch "$BRANCH" "$REPO" "$SRC_DIR" -q
  fi
  # standalone repo: crate/ at root. monorepo: under mneme/.
  ROOT="$SRC_DIR"; [ -d "$SRC_DIR/mneme/crate" ] && ROOT="$SRC_DIR/mneme"

  ok "Source at $SRC_DIR"
}

# --- 3. build addon (source-build fallback only) ----------------------------
build_addon() {
  info "Building native addon (this takes ~1-2 min the first time)"
  local node_dir="$ROOT/crate/mneme-node"
  ( cd "$node_dir" && npm install --silent && npx napi build --release ) \
    || die "addon build failed"
  # napi build names the addon from package.json's napi.name ("singulance-amr"), not "mneme" —
  # glob for whatever .node napi actually produced instead of hardcoding a name that was never
  # right (this used to always die here after a successful build; see native.js's own resolver
  # for the same platform-triple convention).
  local built_addon
  built_addon="$(ls "$node_dir"/*.node 2>/dev/null | head -1)"
  [ -n "$built_addon" ] || die "no .node addon produced in $node_dir"
  ok "Built $built_addon"
}

# --- 4. install CLI (source-build fallback only) ----------------------------
install_cli() {
  local node_dir="$ROOT/crate/mneme-node"
  cat > "$BIN_DIR/icarus" <<EOF
#!/usr/bin/env bash
exec node "$node_dir/mneme-cli.js" "\$@"
EOF
  chmod +x "$BIN_DIR/icarus"
  ok "Installed CLI → $BIN_DIR/icarus"
}

# --- 5. config + PATH + HIVEMIND OAuth (both paths) -------------------------
write_config() {
  local cfg="$HOME_DIR/config.json"
  # Default embeddings provider: OpenRouter's real baai/bge-m3 (openrouter.ai/baai/bge-m3,
  # verified live: native 1024-dim output, matches `dim` below exactly). LITELLM_BASE_URL still
  # overrides this wholesale for anyone pointing at their own LiteLLM/blaiq gateway instead.
  local embed_endpoint="${LITELLM_BASE_URL:-https://openrouter.ai/api/v1}"
  local embed_model="bge-m3"
  [ -z "${LITELLM_BASE_URL:-}" ] && embed_model="baai/bge-m3"
  [ -f "$cfg" ] || cat > "$cfg" <<EOF
{
  "dataRoot": "$DATA_DIR",
  "dim": 1024,
  "embeddings": {
    "disabled": true,
    "endpoint": "$embed_endpoint",
    "model": "$embed_model",
    "apiKey": null
  },
  "llm": {
    "disabled": true,
    "provider": "openrouter",
    "endpoint": "https://openrouter.ai/api/v1",
    "model": "anthropic/claude-3.5-haiku",
    "apiKey": null
  },
  "hivemind": { "connected": false },
  "installation": { "profile": "$INSTALL_PROFILE" }
}
EOF
  ok "Config → $cfg"
}

ensure_path() {
  # The installer always runs in a child shell (especially under `curl | bash`), so its current
  # $PATH tells us nothing about the user's *next* terminal.  The old "only modify the rc file
  # for $SHELL when BIN_DIR is absent right now" check was therefore wrong in two ways: a child
  # process could suppress persistent setup, and Bash login shells, interactive Bash, Zsh, and
  # POSIX shells did not all receive the command path.  Install an idempotent managed block in
  # every normal shell entry point instead.  Do not create .bash_profile: creating it changes
  # Bash's startup precedence and can prevent an existing .profile from being read.
  local line="export PATH=\"$BIN_DIR:\$PATH\""
  local rc
  local -a rcs=("$HOME/.profile" "$HOME/.bashrc" "$HOME/.zshrc")
  [ -e "$HOME/.bash_profile" ] && rcs+=("$HOME/.bash_profile")
  [ -e "$HOME/.bash_login" ] && rcs+=("$HOME/.bash_login")

  for rc in "${rcs[@]}"; do
    if ! install_path_block "$rc" "$line"; then
      warn "Could not persist ICARUS PATH in $rc — add manually: $line"
    fi
  done

  # Updating this process makes every remaining installer command use the normal command name.
  # A child cannot mutate its parent shell, so make the one-command recovery explicit while the
  # persistent setup guarantees that all subsequently opened terminals work without it.
  case ":$PATH:" in *":$BIN_DIR:"*) ;; *) export PATH="$BIN_DIR:$PATH" ;; esac
  hash -r 2>/dev/null || true
  ok "ICARUS command path configured for new Bash, Zsh, and POSIX-shell terminals"
  dim "    This installer cannot change the shell that launched it; use it here now with: export PATH=\"$BIN_DIR:\$PATH\""
}

install_path_block() {
  local rc="$1" line="$2" tmp
  local start='# >>> ICARUS PATH >>>' end='# <<< ICARUS PATH <<<'
  if [ -e "$rc" ] && [ ! -w "$rc" ]; then return 1; fi
  mkdir -p "$(dirname "$rc")" || return 1
  [ -e "$rc" ] || : > "$rc" || return 1
  tmp="$rc.icarus-path.$$"
  # Remove our previous marked block and the old one-line installer form, then append exactly
  # one current block.  A malformed block is left untouched rather than risking loss of a user
  # startup file.
  if ! awk -v start="$start" -v end="$end" -v legacy="$line" '
    $0 == start { if (inside) exit 2; inside = 1; next }
    inside && $0 == end { inside = 0; next }
    !inside && $0 != legacy { print }
    END { if (inside) exit 3 }
  ' "$rc" > "$tmp"; then
    rm -f "$tmp"
    return 1
  fi
  {
    printf '\n%s\n%s\n%s\n' "$start" "$line" "$end"
  } >> "$tmp" || { rm -f "$tmp"; return 1; }
  mv "$tmp" "$rc"
}

# `curl -fsSL ... | bash` makes bash's OWN stdin the pipe FROM curl, not the user's keyboard —
# `[ -t 0 ]` is always false there even when the user is sitting at a real interactive terminal.
# That's exactly why this installer used to silently skip straight to "run later" messages after
# a `curl | bash` install (a real user reported it as looking "stuck"/abandoned) instead of
# actually guiding them. /dev/tty is the real fix every major curl-pipe installer uses (rustup,
# nvm, homebrew): it's the controlling terminal device, reachable independently of stdin, so
# reads against it work even mid-pipe. Only genuinely non-interactive contexts (CI, a script
# with no controlling terminal at all) fail this check — a real curl|bash-in-a-terminal user
# does not.
#
# `[ -r /dev/tty ] && [ -w /dev/tty ]` alone is NOT enough: those check the device node's
# permission BITS, which can be readable/writable even when nothing is actually attached to open
# it as a controlling terminal — a genuinely detached process (found testing this exact script:
# a sandboxed tool context with no session TTY) passes that check and then fails with "device
# not configured" the moment something actually tries to read/write it. Attempt a real, harmless
# open-for-read instead and trust its exit status, not the permission bits. The `2>/dev/null`
# MUST be on the braced group, not the inner command — bash reports a failed redirection's own
# setup error before a same-command stderr redirect can catch it (confirmed by testing: the
# inner-command form leaked a raw "Device not configured" line straight to the terminal even
# with `2>/dev/null` right there — exactly the scary-looking noise this function exists to avoid).
has_tty() { { : < /dev/tty; } 2>/dev/null; }

choose_install_profile() {
  case "$INSTALL_PROFILE" in memory|knowledge|harness) ;; *)
    warn "Unknown ICARUS_INSTALL_PROFILE=$INSTALL_PROFILE; using memory"
    INSTALL_PROFILE="memory" ;;
  esac
  if ! has_tty; then
    info "Install profile: $INSTALL_PROFILE (set ICARUS_INSTALL_PROFILE=knowledge|harness to choose non-interactively)"
    return 0
  fi
  step "Choose how ICARUS starts on this machine"
  dim "  1) ICARUS V2 — Agent Memory (recommended)"
  dim "     Local .amr memory filesystem, lexical/BM25 recall, and optional MCP. No model, daemon, or harness required."
  dim "  2) ICARUS V2 + Knowledge Space (preview)"
  dim "     Agent Memory plus the optional local document-extraction and embedding sidecars."
  dim "  3) ICARUS V2 + Harness"
  dim "     Agent Memory plus opt-in governed-task instructions for high-risk repository work."
  read -r -p "  Choice [1/2/3, default 1]: " profile_choice < /dev/tty
  case "$profile_choice" in
    2) INSTALL_PROFILE="knowledge" ;;
    3) INSTALL_PROFILE="harness" ;;
    *) INSTALL_PROFILE="memory" ;;
  esac
  ok "Selected: ICARUS V2 ${INSTALL_PROFILE}"
}

# All four guided steps read via bash's own `read ... < /dev/tty` (the single-read pattern every
# curl-pipe installer relies on, well-proven) and then call the matching icarus subcommand with
# the answer already in hand via flags -- NEVER handing off tty control to a long-lived node
# child process for more than the split-second of one non-interactive invocation. Earlier version
# of this function spawned `icarus setup` (a single Node process doing 4+ sequential /dev/tty
# reads) directly as install.sh's child -- a real test of the actual published `curl | bash`
# install showed that process dying silently after its very first question, no error printed
# (consistent with a signal-based kill, not a JS exception) -- most likely a controlling-
# terminal/process-group interaction specific to being spawned from inside a shell pipeline
# (`curl url | bash`), since a plain interactive `icarus setup` run (not spawned by install.sh)
# had no such issue in any of this session's own testing. Untested unknown, so removed the
# dependency on it entirely rather than trying to explain away one unreproduced failure.
guided_setup() {
  if ! has_tty; then
    warn "No controlling terminal — skipping guided setup."
    dim "    Run later:  icarus setup   (or individually: icarus mcp install / connect-llm / connect-embeddings / connect)"
    return 0
  fi
  printf '\n'
  dim "Continuing with guided setup. Press Ctrl+C at any point to stop — whatever"
  dim "step you're on can always be re-run later with the command shown for it."

  step "Step 1/4 — local memory is ready"
  dim "  Choose which coding agents to connect at the end of installation."
  if [ "$INSTALL_PROFILE" = "knowledge" ]; then
    warn "Knowledge Space is not enabled by this installer yet. ICARUS is ready in lexical memory mode."
    dim "    Local extraction and embedding sidecars are intentionally not advertised as installed until they can be provisioned and supervised on this machine."
  elif [ "$INSTALL_PROFILE" = "harness" ]; then
    dim "    Harness selected. From a repository root run: icarus mcp install <claude|codex|cursor> --harness"
    dim "    This keeps governance opt-in and bound to the intended repository."
  fi

  step "Step 2/4 — memory generation (distills ingested text into key facts before storing)"
  if [ -n "${OPENROUTER_API_KEY:-}${ANTHROPIC_API_KEY:-}" ]; then
    ok "API key already in the environment — memory generation is enabled, nothing to do."
  else
    dim "  Skip this entirely and ICARUS still works — raw text is stored and searchable as-is."
    dim "    1) OpenRouter (one key, routes to Claude/GPT/etc by model name)"
    dim "    2) Anthropic API key (console.anthropic.com — NOT a Claude.ai subscription login)"
    dim "    3) Skip"
    read -r -p "  Choice [1/2/3]: " llm_choice < /dev/tty
    case "$llm_choice" in
      1) read -r -s -p "  OpenRouter API key: " llm_key < /dev/tty; printf '\n'
         "$BIN_DIR/icarus" connect-llm --provider openrouter --key "$llm_key" ;;
      2) read -r -s -p "  Anthropic API key: " llm_key < /dev/tty; printf '\n'
         "$BIN_DIR/icarus" connect-llm --provider anthropic --key "$llm_key" ;;
      *) "$BIN_DIR/icarus" connect-llm --provider skip ;;
    esac
  fi

  step "Step 3/4 — vector recall (semantic search on top of lexical/BM25)"
  if [ -n "${OPENROUTER_API_KEY:-}${LITELLM_API_KEY:-}" ]; then
    ok "API key already in the environment — vector recall is enabled, nothing to do."
  else
    dim "  Skip this entirely and ICARUS still works — BM25 lexical search needs no vector."
    read -r -p "  Connect an embedding provider (OpenRouter baai/bge-m3)? [y/N] " emb_ans < /dev/tty
    case "$emb_ans" in
      y|Y) read -r -s -p "  OpenRouter API key: " emb_key < /dev/tty; printf '\n'
           "$BIN_DIR/icarus" connect-embeddings --key "$emb_key" ;;
      *) dim "    Skipped — running lexical-only (BM25) until you run: icarus connect-embeddings" ;;
    esac
  fi

  step "Step 4/4 — ICARUS developer account (optional)"
  read -r -p "  Sign in with email or Google? Local memory needs no account. [y/N] " hm_ans < /dev/tty
  case "$hm_ans" in
    y|Y)
      if "$BIN_DIR/icarus" connect --oauth-only; then
        :
      else
        warn "Developer sign-in did not complete. Local memory remains available; retry with icarus connect."
      fi ;;
    *) dim "    Skipped. Run later:  icarus connect" ;;
  esac
}

connect_coding_agents() {
  local choice="${ICARUS_INSTALL_AGENTS:-}" help
  if [ -z "$choice" ]; then
    if ! has_tty; then
      dim "Connect coding agents later: icarus mcp install --global"
      return 0
    fi
    step "Which coding tools should ICARUS connect?"
    dim "  User-wide MCP setup; your current repository stays unchanged."
    dim "  1) Auto — all detected supported agents (recommended)"
    dim "  2) Codex"
    dim "  3) Claude Code"
    dim "  4) Cursor"
    dim "  5) Skip"
    read -r -p "  Choice [1/2/3/4/5, default 1]: " choice < /dev/tty
  fi
  # During a release, main/install.sh may be newer than releases/latest.
  # Older CLIs ignore unknown switches; never let --global become a repo install.
  case "$choice" in 5|skip) dim "Skipped. Connect later: icarus mcp install --global"; return 0 ;; esac
  help=$("$BIN_DIR/icarus" --help)
  # In-shell matching avoids a grep -q / printf SIGPIPE under pipefail.
  case "$help" in
    *'user-wide setup'*) ;;
    *) warn "This CLI needs an update for user-wide agent selection. Run icarus update, then icarus mcp install --global."; return 0 ;;
  esac
  case "$choice" in
    ''|1|auto) "$BIN_DIR/icarus" mcp install --global ;;
    2|codex) "$BIN_DIR/icarus" mcp install codex --global ;;
    3|claude) "$BIN_DIR/icarus" mcp install claude --global ;;
    4|cursor) "$BIN_DIR/icarus" mcp install cursor --global ;;
    5|skip) dim "Skipped. Connect later: icarus mcp install --global" ;;
    *) warn "Unknown agent choice — nothing connected. Run: icarus mcp install --global" ;;
  esac
}

telemetry_consent() {
  if ! has_tty; then
    dim "Anonymous telemetry is off by default. Enable later: icarus telemetry enable"
    return 0
  fi
  step "Optional — anonymous ICARUS usage metrics"
  dim "  Help measure active installs, MCP setup, memory activity, and harness adoption."
  dim "  Never sent: prompts, memories, source code, repository paths, credentials, or account identity."
  read -r -p "  Share anonymous lifecycle metadata? [y/N] " telemetry_answer < /dev/tty
  case "$telemetry_answer" in
    y|Y)
      "$BIN_DIR/icarus" telemetry enable || warn "telemetry could not be enabled; ICARUS remains fully functional"
      ;;
    *) dim "    Kept off. You can enable it later with: icarus telemetry enable" ;;
  esac
}

install_launchd() {
  if [ "$(uname -s)" != "Darwin" ]; then return 0; fi
  local plist="$HOME/Library/LaunchAgents/ai.icarus.daemon.plist"
  mkdir -p "$HOME/Library/LaunchAgents"
  cat > "$plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>ai.icarus.daemon</string>
  <key>ProgramArguments</key>
  <array>
    <string>$BIN_DIR/icarus</string>
    <string>daemon</string>
    <string>--run</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>$HOME_DIR/daemon.log</string>
  <key>StandardErrorPath</key>
  <string>$HOME_DIR/daemon.log</string>
</dict>
</plist>
EOF
  launchctl unload "$plist" >/dev/null 2>&1 || true
  launchctl load "$plist" >/dev/null 2>&1 || true
  ok "launchd KeepAlive: $plist"
}

# --- 6. verify (both paths) --------------------------------------------------
verify() {
  info "Verifying"
  if [ "$USED_BINARY" = "1" ]; then
    "$BIN_DIR/icarus" --version >/dev/null 2>&1 || die "binary failed its version preflight after install"
  else
    # Load through native.js's own platform-triple resolver — the same path mneme-cli.js uses —
    # instead of a hardcoded filename, so this check tracks whatever napi actually names the addon.
    node -e "require('$ROOT/crate/mneme-node/native.js'); console.log('addon loads ok')" \
      || die "addon failed to load"
  fi
  ok "ICARUS installed"
}

main() {
  refuse_native_windows
  banner
  choose_install_profile
  if try_binary_install; then
    write_config
    ensure_path
    verify
  else
    ensure_toolchain
    fetch_src
    build_addon
    install_cli
    write_config
    ensure_path
    verify
  fi

  guided_setup
  telemetry_consent
  install_launchd

  printf '\n'
  ok "Done. Try:  icarus status"
  if [ "$USED_BINARY" = "1" ]; then
    dim "Docs: ${REPO}#readme"
  else
    dim "Docs: $ROOT/README.md   Thesis: $ROOT/THESIS.md"
  fi
  connect_coding_agents
}

main "$@"
