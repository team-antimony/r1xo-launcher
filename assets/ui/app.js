// SPDX-License-Identifier: GPL-3.0-only
(() => {
  "use strict";

  const $ = (id) => document.getElementById(id);

  let deleteArmed = false;
  let deleteArmTimer = null;
  let resetPrefixArmed = false;
  let resetPrefixTimer = null;
  let toastTimer = null;
  let lastBusy = false;
  let clientRunning = false;
  let serverRunning = false;
  let runnersSupported = false;
  let installedRunnerIds = {};

  function post(msg) {
    if (window.ipc && typeof window.ipc.postMessage === "function") {
      window.ipc.postMessage(JSON.stringify(msg));
    }
  }

  function setValueSafe(el, value) {
    if (el && document.activeElement !== el) {
      el.value = value;
    }
  }

  function showToast(message, kind = "ok") {
    const el = $("toast");
    if (!el) return;
    el.textContent = message;
    el.className = `toast toast-${kind}`;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      el.classList.add("hidden");
    }, 3200);
  }

  function formatBytes(n) {
    if (!n || n <= 0) return "0 B";
    if (n < 1024) return `${n} B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
    return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  }

  // ---- Tabs ----
  function switchTab(target) {
    if (target === "runners" && !runnersSupported) return;
    document.querySelectorAll(".tab-btn").forEach((b) => {
      const active = b.dataset.tab === target;
      b.classList.toggle("active", active);
      b.setAttribute("aria-selected", active ? "true" : "false");
    });
    document.querySelectorAll(".view").forEach((v) => {
      v.classList.toggle("active", v.id === `view-${target}`);
    });
  }

  document.querySelectorAll(".tab-btn").forEach((btn) => {
    btn.addEventListener("click", () => switchTab(btn.dataset.tab));
  });

  $("btn-goto-releases").addEventListener("click", () => switchTab("releases"));

  // ---- Keyboard Shortcuts & Native Desktop Guardrails ----
  document.addEventListener("keydown", (e) => {
    if ((e.ctrlKey || e.metaKey) && !e.altKey) {
      if (e.key === "1") { e.preventDefault(); switchTab("play"); return; }
      if (e.key === "2") { e.preventDefault(); switchTab("releases"); return; }
      if (e.key === "3") { e.preventDefault(); switchTab("settings"); return; }
      if (e.key === "4" && runnersSupported) { e.preventDefault(); switchTab("runners"); return; }
      // Prevent accidental browser print/save dialogs
      if (e.key === "p" || e.key === "P" || e.key === "s" || e.key === "S") {
        e.preventDefault();
        return;
      }
    }
    if (e.key === "F5") {
      e.preventDefault();
      const activeTab = document.querySelector(".tab-btn.active")?.dataset.tab;
      if (activeTab === "releases") {
        post({ type: "check_updates" });
      } else if (activeTab === "runners" && runnersSupported) {
        post({ type: "refresh_runners" });
      } else {
        post({ type: "recheck_game" });
      }
    }
  });

  // Suppress default browser context menu outside editable inputs and log text
  document.addEventListener("contextmenu", (e) => {
    const tag = e.target?.tagName;
    const isEditable = tag === "INPUT" || tag === "TEXTAREA" || e.target?.closest?.(".log-box");
    if (!isEditable) {
      e.preventDefault();
    }
  });

  // ---- Profile Controls ----
  const TRASH_SVG = '<svg class="ic" aria-hidden="true"><use href="#ic-trash" /></svg><span class="icon-label">Delete</span>';

  function resetDeleteArm() {
    deleteArmed = false;
    clearTimeout(deleteArmTimer);
    const btn = $("btn-del-profile");
    btn.innerHTML = TRASH_SVG;
    btn.title = "Delete selected profile";
    btn.classList.remove("btn-danger-confirm");
  }

  $("profile-select").addEventListener("change", (e) => {
    resetDeleteArm();
    post({ type: "select_profile", name: e.target.value });
  });

  $("btn-new-profile").addEventListener("click", () => {
    resetDeleteArm();
    $("profile-select-row").classList.add("hidden");
    $("profile-new-row").classList.remove("hidden");
    $("new-profile-input").value = "";
    $("new-profile-input").focus();
  });

  function cancelNewProfile() {
    $("profile-new-row").classList.add("hidden");
    $("profile-select-row").classList.remove("hidden");
  }

  function submitNewProfile() {
    const name = $("new-profile-input").value.trim();
    if (name) {
      post({ type: "create_profile", name });
    }
    cancelNewProfile();
  }

  $("btn-cancel-profile").addEventListener("click", cancelNewProfile);
  $("btn-save-profile").addEventListener("click", submitNewProfile);
  $("new-profile-input").addEventListener("keydown", (e) => {
    if (e.key === "Enter") { e.preventDefault(); submitNewProfile(); }
    if (e.key === "Escape") { e.preventDefault(); cancelNewProfile(); }
  });

  $("btn-del-profile").addEventListener("click", () => {
    const current = $("profile-select").value;
    if (!current || current === "default") return;
    if (!deleteArmed) {
      deleteArmed = true;
      const btn = $("btn-del-profile");
      btn.textContent = "Confirm?";
      btn.classList.add("btn-danger-confirm");
      clearTimeout(deleteArmTimer);
      deleteArmTimer = setTimeout(resetDeleteArm, 3500);
      return;
    }
    resetDeleteArm();
    post({ type: "delete_profile", name: current });
  });

  // ---- Game Directory & Folder Actions ----
  $("btn-browse-game").addEventListener("click", () => post({ type: "pick_game_dir" }));
  $("btn-autofind-game").addEventListener("click", () => post({ type: "auto_find_game" }));
  $("btn-recheck-game").addEventListener("click", () => post({ type: "recheck_game" }));
  $("btn-open-game").addEventListener("click", () => post({ type: "open_dir", target: "game" }));
  $("btn-open-staging").addEventListener("click", () => post({ type: "open_dir", target: "staging" }));
  $("btn-open-logs").addEventListener("click", () => post({ type: "open_dir", target: "logs" }));

  function commitGameDir() {
    post({ type: "set_game_dir", path: $("game-dir").value.trim() });
  }
  $("game-dir").addEventListener("change", commitGameDir);
  $("game-dir").addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      commitGameDir();
      $("game-dir").blur();
    }
  });

  // ---- Config Patch ----
  function emitConfigPatch() {
    post({
      type: "save_config",
      patch: {
        player_name: $("player-name").value.trim(),
        skip_intro: $("skip-intro").checked,
        close_on_launch: $("close-on-launch").checked,
        video_resolution: $("video-res").value,
        video_window_mode: $("video-mode").value,
        video_refresh: $("video-refresh").value,
        game_server: $("cfg-server").value.trim(),
        master: $("cfg-master").value.trim(),
        game_args: $("cfg-args").value.trim(),
        lang: $("cfg-lang").value,
        ui_theme: $("cfg-ui-theme").value,
        ui_hide_unsupported: $("cfg-hide-unsupported").checked,
        input_raw: $("cfg-input-raw").checked,
        input_gamepad: $("cfg-input-gamepad").checked,
        client_disable_cef: $("cfg-disable-cef").checked,
        steam: $("cfg-steam").value,
        steam_app_id: $("cfg-steam-app-id").value.trim(),
        steam_tcls: $("cfg-steam-tcls").checked,
        discord: $("cfg-discord").checked,
        discord_invite: $("cfg-discord-invite").checked,
        channel: $("cfg-channel").value,
        auto_update_client: $("cfg-auto-client").checked,
        auto_update_server: $("cfg-auto-server").checked,
        show_button_labels: $("cfg-show-labels").checked,
      },
    });
  }

  [
    "player-name", "skip-intro", "close-on-launch",
    "video-res", "video-mode", "video-refresh",
    "cfg-server", "cfg-master", "cfg-args", "cfg-lang",
    "cfg-ui-theme", "cfg-hide-unsupported", "cfg-input-raw", "cfg-input-gamepad", "cfg-disable-cef",
    "cfg-steam", "cfg-steam-app-id", "cfg-steam-tcls",
    "cfg-discord", "cfg-discord-invite",
    "cfg-channel", "cfg-auto-client", "cfg-auto-server", "cfg-show-labels",
  ].forEach((id) => {
    $(id).addEventListener("change", emitConfigPatch);
  });

  // ---- Launch, Stop & Releases ----
  $("btn-play").addEventListener("click", () => {
    post({ type: clientRunning ? "stop_client" : "launch_client" });
  });
  $("btn-host").addEventListener("click", () => {
    post({ type: serverRunning ? "stop_server" : "launch_server" });
  });
  $("btn-check-updates").addEventListener("click", () => post({ type: "check_updates" }));
  $("btn-install-launcher").addEventListener("click", () => post({ type: "install_release", component: "launcher" }));
  $("btn-install-client").addEventListener("click", () => post({ type: "install_release", component: "client" }));
  $("btn-verify-client").addEventListener("click", () => post({ type: "verify_release", component: "client" }));
  $("btn-install-server").addEventListener("click", () => post({ type: "install_release", component: "server" }));
  $("btn-verify-server").addEventListener("click", () => post({ type: "verify_release", component: "server" }));
  $("btn-export-logs").addEventListener("click", () => post({ type: "export_support_logs" }));
  $("btn-shortcut-desktop").addEventListener("click", () => post({ type: "create_shortcut", target: "desktop" }));
  $("btn-shortcut-start-menu").addEventListener("click", () => post({ type: "create_shortcut", target: "start_menu" }));

  // ---- Linux Wine Runners & DXVK Controls ----
  function emitWinePrefs() {
    post({
      type: "save_wine_prefs",
      patch: {
        runner_mode: $("runner-select").value,
        prefer_system_wine: $("runner-prefer-system").checked,
        custom_wine_bin: $("runner-custom-bin").value.trim(),
        custom_prefix: $("runner-prefix").value.trim(),
        enable_dxvk: $("runner-dxvk").checked,
        esync: $("runner-esync").checked,
        fsync: $("runner-fsync").checked,
      },
    });
  }

  [
    "runner-select",
    "runner-prefer-system",
    "runner-custom-bin",
    "runner-prefix",
    "runner-dxvk",
    "runner-esync",
    "runner-fsync",
  ].forEach((id) => {
    const el = $(id);
    if (el) el.addEventListener("change", emitWinePrefs);
  });

  $("btn-pick-wine-bin")?.addEventListener("click", () => post({ type: "pick_wine_bin" }));
  $("btn-pick-prefix")?.addEventListener("click", () => post({ type: "pick_wine_prefix" }));
  $("btn-open-prefix")?.addEventListener("click", () => post({ type: "open_dir", target: "prefix" }));
  $("btn-refresh-runners")?.addEventListener("click", () => post({ type: "refresh_runners" }));
  $("btn-apply-dxvk")?.addEventListener("click", () => post({ type: "apply_dxvk" }));

  const RESET_PREFIX_SVG = '<svg class="ic" aria-hidden="true"><use href="#ic-trash" /></svg><span class="icon-label">Reset</span>';
  function resetPrefixArm() {
    resetPrefixArmed = false;
    clearTimeout(resetPrefixTimer);
    const btn = $("btn-reset-prefix");
    if (btn) {
      btn.innerHTML = RESET_PREFIX_SVG;
      btn.classList.remove("btn-danger-confirm");
    }
  }
  $("btn-reset-prefix")?.addEventListener("click", () => {
    if (!resetPrefixArmed) {
      resetPrefixArmed = true;
      const btn = $("btn-reset-prefix");
      btn.textContent = "Confirm?";
      btn.classList.add("btn-danger-confirm");
      clearTimeout(resetPrefixTimer);
      resetPrefixTimer = setTimeout(resetPrefixArm, 3500);
      return;
    }
    resetPrefixArm();
    post({ type: "reset_prefix" });
  });

  ["soda", "wine_proton", "ge_proton", "dxvk"].forEach((kind) => {
    $(`btn-install-${kind}`)?.addEventListener("click", () => {
      post({ type: "install_runner", kind });
    });
    $(`btn-remove-${kind}`)?.addEventListener("click", () => {
      const id = installedRunnerIds[kind];
      if (id) {
        post({ type: "remove_runner", id, is_dxvk: kind === "dxvk" });
      }
    });
  });

  // ---- Log Drawer ----
  $("btn-toggle-log").addEventListener("click", () => {
    const drawer = $("log-drawer");
    const open = drawer.classList.toggle("hidden") === false;
    $("btn-toggle-log").setAttribute("aria-expanded", open ? "true" : "false");
    if (open) {
      const box = $("log-output");
      box.scrollTop = box.scrollHeight;
    }
  });

  const classifyStatusLevel = R1LogFormat.classifyStatusLevel;

  function appendLogLine(line) {
    const box = $("log-output");
    const row = document.createElement("div");
    row.className = "log-line";

    const span = (cls, text) => {
      const el = document.createElement("span");
      el.className = cls;
      el.textContent = text;
      return el;
    };

    const parsed = R1LogFormat.parseLogLine(line);
    if (parsed.structured) {
      row.appendChild(span("log-ts", parsed.ts + " "));
      row.appendChild(span(`log-lvl log-lvl-${parsed.levelName}`, parsed.level));
      if (parsed.tag) row.appendChild(span("log-tag", " " + parsed.tag));
      row.appendChild(span(`log-msg log-msg-${parsed.levelName}`, parsed.body));
    } else {
      if (parsed.prefix) row.appendChild(span("log-tag", parsed.prefix + " "));
      row.appendChild(span(`log-msg log-msg-${parsed.levelName}`, parsed.body));
    }

    box.appendChild(row);
    box.scrollTop = box.scrollHeight;
  }

  $("btn-clear-logs").addEventListener("click", () => {
    $("log-output").textContent = "";
    showToast("Cleared log view", "ok");
  });

  $("btn-copy-logs").addEventListener("click", () => {
    const box = $("log-output");
    const text = box.children.length
      ? Array.from(box.children, (el) => el.textContent || "").join("\n")
      : (box.textContent || "");
    if (!text) {
      showToast("Log is empty", "warn");
      return;
    }
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(
        () => showToast("Copied log to clipboard", "ok"),
        () => showToast("Clipboard copy failed", "warn")
      );
    }
  });

  // ---- Appearance / Theme ----
  function emitTheme() {
    post({
      type: "apply_theme",
      id: $("theme-select").value,
      accent_hex: $("theme-accent").value.trim() || null,
      rounding: Number($("theme-rounding").value),
      density: $("theme-density").value,
    });
  }

  $("theme-select").addEventListener("change", () => {
    post({ type: "apply_theme", id: $("theme-select").value });
  });

  $("theme-accent-picker").addEventListener("input", (e) => {
    $("theme-accent").value = e.target.value;
  });
  $("theme-accent-picker").addEventListener("change", (e) => {
    $("theme-accent").value = e.target.value;
    emitTheme();
  });
  $("theme-accent").addEventListener("change", () => {
    const val = $("theme-accent").value.trim();
    if (/^#[0-9a-fA-F]{6}$/.test(val)) {
      $("theme-accent-picker").value = val;
    }
    emitTheme();
  });
  $("theme-rounding").addEventListener("input", (e) => {
    $("theme-rounding-val").textContent = `${e.target.value}px`;
  });
  $("theme-rounding").addEventListener("change", emitTheme);
  $("theme-density").addEventListener("change", emitTheme);
  $("btn-reset-theme").addEventListener("click", () => post({ type: "reset_theme" }));

  function submitSaveTheme() {
    const id = $("theme-save-id").value.trim();
    if (id) {
      post({ type: "save_custom_theme", id });
      $("theme-save-id").value = "";
    } else {
      showToast("Enter a theme ID first", "warn");
      $("theme-save-id").focus();
    }
  }
  $("btn-save-theme").addEventListener("click", submitSaveTheme);
  $("theme-save-id").addEventListener("keydown", (e) => {
    if (e.key === "Enter") { e.preventDefault(); submitSaveTheme(); }
  });

  // ---- Host -> WebView Receiver ----
  function renderComponentRelease(prefix, rel, busy) {
    const meta = $(`rel-${prefix}-meta`);
    const badge = $(`rel-${prefix}-badge`);
    const errEl = $(`rel-${prefix}-error`);
    const verify = $(`rel-${prefix}-verify`);
    const installBtn = $(`btn-install-${prefix}`);
    const verifyBtn = $(`btn-verify-${prefix}`);

    const inst = rel.installed_version || "none";
    const lat = rel.latest_version || (rel.error ? "unavailable" : "offline");
    meta.textContent = `Installed: ${inst} | Latest: ${lat}`;

    if (rel.verification_label) {
      badge.textContent = rel.verification_label;
      badge.classList.remove("hidden");
    } else {
      badge.classList.add("hidden");
    }

    if (!rel.latest_version && rel.error) {
      errEl.textContent = rel.error;
      errEl.classList.remove("hidden");
      installBtn.title = rel.error;
    } else if (!rel.latest_version) {
      errEl.classList.add("hidden");
      installBtn.title = "No release metadata available";
    } else {
      errEl.classList.add("hidden");
      installBtn.title = "";
    }

    if (verify) {
      if (rel.verify_message) {
        verify.textContent = rel.verify_message;
        verify.style.color = rel.verify_ok ? "var(--ok)" : "var(--bad)";
        verify.classList.remove("hidden");
      } else {
        verify.classList.add("hidden");
      }
    }

    const labelEl = installBtn.querySelector(".btn-label");
    const labelText = rel.disabled_reason
      ? "Dev Build"
      : !rel.installed_version
        ? "Download"
        : rel.update_available
          ? "Update"
          : "Reinstall";
    if (labelEl) {
      labelEl.textContent = labelText;
    } else {
      installBtn.textContent = labelText;
    }
    if (rel.disabled_reason) {
      installBtn.title = rel.disabled_reason;
    }
    installBtn.disabled = busy || Boolean(rel.disabled_reason) || !rel.latest_version;
    if (verifyBtn) {
      verifyBtn.disabled = busy || !rel.installed_version;
    }
  }

  function renderRunnerRow(kind, row, busy) {
    const meta = $(`run-${kind}-meta`);
    const errEl = $(`run-${kind}-error`);
    const installBtn = $(`btn-install-${kind}`);
    const removeBtn = $(`btn-remove-${kind}`);
    if (!meta || !installBtn) return;

    installedRunnerIds[kind] = row.installed_id || null;
    const inst = row.installed_version || "none";
    const sizeText = row.latest_size_bytes > 0 ? ` (${formatBytes(row.latest_size_bytes)})` : "";
    const lat = row.latest_version ? `${row.latest_version}${sizeText}` : (row.error ? "unavailable" : "checking…");
    meta.textContent = `Installed: ${inst} | Latest: ${lat}`;

    if (!row.latest_version && row.error) {
      errEl.textContent = row.error;
      errEl.classList.remove("hidden");
    } else {
      errEl.classList.add("hidden");
    }

    const labelEl = installBtn.querySelector(".btn-label");
    const labelText = !row.installed_version
      ? "Install"
      : row.update_available
        ? "Update"
        : "Reinstall";
    if (labelEl) labelEl.textContent = labelText;
    installBtn.disabled = busy || !row.latest_version;

    if (removeBtn) {
      removeBtn.classList.toggle("hidden", !row.installed_id);
      removeBtn.disabled = busy;
    }
  }

  function applyState(s) {
    lastBusy = Boolean(s.busy);
    runnersSupported = Boolean(s.runners_supported);
    $("tab-runners")?.classList.toggle("hidden", !runnersSupported);
    $("view-runners")?.classList.toggle("hidden", !runnersSupported);
    if (!runnersSupported && document.querySelector(".tab-btn.active")?.dataset.tab === "runners") {
      switchTab("play");
    }
    $("hdr-version").textContent = `${s.version} (${s.channel})`;
    const statusLine = s.status_line || "Ready";
    const isBusy = Boolean(s.busy || s.checking_updates);
    const statusKind = isBusy ? "busy" : classifyStatusLevel(statusLine);
    $("status-text").textContent = statusLine;
    const dot = $("status-dot");
    dot.classList.toggle("busy", isBusy);
    dot.classList.toggle("error", !isBusy && statusKind === "error");
    dot.classList.toggle("warn", !isBusy && statusKind === "warn");

    if (s.active_theme_css) {
      $("theme-vars").textContent = s.active_theme_css;
    }

    // Profiles
    const profSel = $("profile-select");
    profSel.innerHTML = "";
    (s.profiles || []).forEach((p) => {
      const opt = document.createElement("option");
      opt.value = p;
      opt.textContent = p;
      opt.selected = p === s.active_profile;
      profSel.appendChild(opt);
    });
    $("btn-del-profile").disabled = Boolean(s.busy) || !s.active_profile || s.active_profile === "default";

    // Config (never clobber an input the user is actively typing in)
    const c = s.config || {};
    setValueSafe($("player-name"), c.player_name || "");
    setValueSafe($("game-dir"), c.game_dir || "");
    $("skip-intro").checked = Boolean(c.skip_intro);
    $("close-on-launch").checked = Boolean(c.close_on_launch);
    setValueSafe($("video-res"), c.video_resolution || "");
    setValueSafe($("video-mode"), c.video_window_mode || "");
    setValueSafe($("video-refresh"), c.video_refresh || "");
    setValueSafe($("cfg-server"), c.game_server || "auto");
    setValueSafe($("cfg-master"), c.master || "");
    setValueSafe($("cfg-args"), c.game_args || "");
    setValueSafe($("cfg-lang"), c.lang || "");
    setValueSafe($("cfg-ui-theme"), c.ui_theme || "");
    $("cfg-hide-unsupported").checked = c.ui_hide_unsupported !== false;
    $("cfg-input-raw").checked = c.input_raw !== false;
    $("cfg-input-gamepad").checked = c.input_gamepad !== false;
    $("cfg-disable-cef").checked = Boolean(c.client_disable_cef);
    setValueSafe($("cfg-steam"), c.steam || "auto");
    setValueSafe($("cfg-steam-app-id"), c.steam_app_id || "");
    $("cfg-steam-tcls").checked = c.steam_tcls !== false;
    $("cfg-discord").checked = Boolean(c.discord);
    $("cfg-discord-invite").checked = c.discord_invite !== false;

    if (s.staging_dir) {
      $("staging-dir-display").value = s.staging_dir;
    }

    // Prefs & Themes
    const p = s.prefs || {};
    setValueSafe($("cfg-channel"), p.channel || "release");
    $("cfg-auto-client").checked = Boolean(p.auto_update_client);
    $("cfg-auto-server").checked = Boolean(p.auto_update_server);
    const showLabels = Boolean(p.show_button_labels);
    $("cfg-show-labels").checked = showLabels;
    document.querySelector(".app-shell")?.classList.toggle("show-labels", showLabels);

    const themeSel = $("theme-select");
    themeSel.innerHTML = "";
    (s.themes || []).forEach((t) => {
      const opt = document.createElement("option");
      opt.value = t.id;
      opt.textContent = t.name;
      opt.selected = t.id === p.theme_id;
      themeSel.appendChild(opt);
    });
    const accentHex = p.accent_hex || "#2f80ff";
    setValueSafe($("theme-accent"), accentHex);
    if (/^#[0-9a-fA-F]{6}$/.test(accentHex)) {
      $("theme-accent-picker").value = accentHex;
    }
    const r = p.rounding != null ? p.rounding : 4;
    $("theme-rounding").value = r;
    $("theme-rounding-val").textContent = `${Math.round(r)}px`;
    setValueSafe($("theme-density"), p.density || "comfortable");
    $("btn-reset-theme").classList.toggle("hidden", !s.has_theme_overrides);

    const warnBox = $("wcag-warnings");
    if (s.wcag_warnings && s.wcag_warnings.length > 0) {
      warnBox.textContent = "Contrast warning: " + s.wcag_warnings.join(" | ");
      warnBox.classList.remove("hidden");
    } else {
      warnBox.classList.add("hidden");
    }

    // Detection badge + inline hint
    const det = s.detection || {};
    const badge = $("detect-badge");
    badge.className = "badge " + (det.status === "verified" ? "badge-ok" : det.status === "rejected" ? "badge-bad" : "badge-warn");
    $("detect-text").textContent = det.label || "Unknown";
    badge.title = det.reason || det.exe_path || "";

    const hint = $("detect-hint");
    if (det.status === "rejected" && det.reason) {
      hint.textContent = det.reason;
      hint.className = "field-hint hint-bad";
    } else if (det.status === "not_found") {
      hint.textContent = "Point this to your retail Call of Duty: Online 3.19.26.22 folder (containing codoMP_client_shipRetail.exe).";
      hint.className = "field-hint hint-warn";
    } else {
      hint.className = "field-hint hidden";
    }

    clientRunning = Boolean(s.client_running);
    serverRunning = Boolean(s.server_running);

    const playBtn = $("btn-play");
    const playIc = $("ic-play-cta");
    if (clientRunning) {
      playBtn.className = "btn btn-danger btn-cta";
      playBtn.disabled = lastBusy;
      $("btn-play-label").textContent = lastBusy ? "WORKING…" : "STOP CLIENT";
      playIc.innerHTML = lastBusy ? '<use href="#ic-refresh" />' : '<use href="#ic-square" />';
    } else {
      playBtn.className = "btn btn-primary btn-cta";
      playBtn.disabled = lastBusy || det.status !== "verified";
      $("btn-play-label").textContent = lastBusy ? "WORKING…" : "PLAY GAME";
      playIc.innerHTML = lastBusy ? '<use href="#ic-refresh" />' : '<use href="#ic-play" />';
    }
    playIc.classList.toggle("ic-spin", lastBusy);

    const hostBtn = $("btn-host");
    const hostIc = $("ic-host-cta");
    if (serverRunning) {
      hostBtn.className = "btn btn-danger-outline btn-host";
      hostBtn.disabled = lastBusy;
      $("btn-host-label").textContent = "STOP SERVER";
      hostIc.innerHTML = '<use href="#ic-square" />';
    } else {
      hostBtn.className = "btn btn-outline btn-host";
      hostBtn.disabled = lastBusy || !s.server_available;
      $("btn-host-label").textContent = "HOST SERVER";
      hostIc.innerHTML = '<use href="#ic-server" />';
    }
    $("host-hint").classList.toggle("hidden", Boolean(s.server_available || serverRunning));

    const checkBtn = $("btn-check-updates");
    checkBtn.disabled = Boolean(s.checking_updates || s.busy);
    $("btn-check-updates-label").textContent = s.checking_updates ? "Checking…" : "Check Updates";
    $("ic-check-updates").classList.toggle("ic-spin", Boolean(s.checking_updates));

    // Releases
    const rels = s.releases || {};
    if (rels.launcher) renderComponentRelease("launcher", rels.launcher, lastBusy);
    if (rels.client) renderComponentRelease("client", rels.client, lastBusy);
    if (rels.server) renderComponentRelease("server", rels.server, lastBusy);
    const anyUpdate = Boolean(
      (rels.launcher && rels.launcher.update_available) ||
      (rels.client && rels.client.update_available) ||
      (rels.server && rels.server.update_available)
    );
    $("upd-dot").classList.toggle("hidden", !anyUpdate);

    const footerMaster = $("footer-master");
    if (rels.master) {
      $("master-status").textContent = `Master (${rels.master.endpoint}): ${rels.master.status} | ${rels.master.reachable_servers}/${rels.master.listed_servers} servers reachable`;
      footerMaster.textContent = `${rels.master.reachable_servers}/${rels.master.listed_servers} servers`;
      footerMaster.title = `Master ${rels.master.endpoint}: ${rels.master.status}`;
      footerMaster.classList.remove("hidden");
    } else {
      $("master-status").textContent = s.checking_updates ? "Master: checking…" : "Master: unavailable";
      footerMaster.classList.add("hidden");
    }

    // Linux Wine Runners & DXVK
    if (runnersSupported && s.runners) {
      const rn = s.runners;
      const sel = $("runner-select");
      if (sel && document.activeElement !== sel) {
        sel.innerHTML = "";
        (rn.options || []).forEach((o) => {
          const opt = document.createElement("option");
          opt.value = o.value;
          opt.textContent = o.label;
          opt.selected = o.value === rn.runner_mode;
          sel.appendChild(opt);
        });
      }
      const isCustom = rn.runner_mode === "custom";
      $("runner-custom-label")?.classList.toggle("hidden", !isCustom);
      $("runner-custom-row")?.classList.toggle("hidden", !isCustom);
      setValueSafe($("runner-custom-bin"), rn.custom_wine_bin || "");
      setValueSafe($("runner-prefix"), rn.custom_prefix || "");
      if ($("runner-prefix")) {
        $("runner-prefix").placeholder = `Default (${rn.default_prefix})`;
      }
      if ($("runner-prefer-system")) $("runner-prefer-system").checked = Boolean(rn.prefer_system_wine);
      if ($("runner-dxvk")) $("runner-dxvk").checked = Boolean(rn.enable_dxvk);
      if ($("runner-esync")) $("runner-esync").checked = Boolean(rn.esync);
      if ($("runner-fsync")) $("runner-fsync").checked = Boolean(rn.fsync);

      const badge = $("runner-active-badge");
      if (badge) {
        badge.textContent = rn.active_summary || "No runner";
        badge.className = rn.active_summary?.includes("none installed") ? "badge badge-warn" : "badge badge-ok";
      }
      if ($("runner-env-summary")) {
        $("runner-env-summary").textContent = rn.env_summary || "";
      }

      const refBtn = $("btn-refresh-runners");
      if (refBtn) refBtn.disabled = Boolean(rn.checking || lastBusy);
      if ($("btn-refresh-runners-label")) {
        $("btn-refresh-runners-label").textContent = rn.checking ? "Refreshing…" : "Refresh";
      }
      $("ic-refresh-runners")?.classList.toggle("ic-spin", Boolean(rn.checking));

      const applyDxvk = $("btn-apply-dxvk");
      if (applyDxvk) {
        applyDxvk.classList.toggle("hidden", !rn.dxvk_installed);
        applyDxvk.disabled = lastBusy;
      }
      const resetBtn = $("btn-reset-prefix");
      if (resetBtn) resetBtn.disabled = lastBusy || clientRunning || serverRunning;

      const cat = rn.catalog || {};
      if (cat.soda) renderRunnerRow("soda", cat.soda, lastBusy);
      if (cat.wine_proton) renderRunnerRow("wine_proton", cat.wine_proton, lastBusy);
      if (cat.ge_proton) renderRunnerRow("ge_proton", cat.ge_proton, lastBusy);
      if (cat.dxvk) renderRunnerRow("dxvk", cat.dxvk, lastBusy);
    }
  }

  window.__r1xoReceive = (msg) => {
    if (!msg || !msg.type) return;
    if (msg.type === "state") {
      applyState(msg.data);
    } else if (msg.type === "log") {
      appendLogLine(msg.line);
      $("status-text").textContent = msg.line;
    } else if (msg.type === "toast") {
      showToast(msg.message, msg.kind || "ok");
    } else if (msg.type === "expand_log") {
      $("log-drawer").classList.remove("hidden");
      $("btn-toggle-log").setAttribute("aria-expanded", "true");
      const box = $("log-output");
      box.scrollTop = box.scrollHeight;
    } else if (msg.type === "progress") {
      const prefix = msg.component === "launcher" ? "launcher" : msg.component === "server" ? "server" : "client";
      const wrap = $(`rel-${prefix}-prog-wrap`);
      const prog = $(`rel-${prefix}-prog`);
      const text = $(`rel-${prefix}-prog-text`);
      if (msg.stage === "Complete") {
        wrap.classList.add("hidden");
      } else {
        wrap.classList.remove("hidden");
        if (msg.total && msg.total > 0) {
          const pct = Math.min(100, Math.round((msg.downloaded * 100) / msg.total));
          prog.value = pct;
          text.textContent = `${msg.stage} ${pct}% (${formatBytes(msg.downloaded)} / ${formatBytes(msg.total)})`;
        } else {
          prog.removeAttribute("value");
          text.textContent = msg.downloaded > 0 ? `${msg.stage} (${formatBytes(msg.downloaded)})` : msg.stage;
        }
      }
    } else if (msg.type === "runner_progress") {
      const wrap = $(`run-${msg.kind}-prog-wrap`);
      const prog = $(`run-${msg.kind}-prog`);
      const text = $(`run-${msg.kind}-prog-text`);
      if (!wrap || !prog || !text) return;
      if (msg.stage === "Complete") {
        wrap.classList.add("hidden");
      } else {
        wrap.classList.remove("hidden");
        if (msg.total && msg.total > 0 && msg.stage === "Downloading") {
          const pct = Math.min(100, Math.round((msg.downloaded * 100) / msg.total));
          prog.value = pct;
          text.textContent = `${msg.stage} ${pct}% (${formatBytes(msg.downloaded)} / ${formatBytes(msg.total)})`;
        } else {
          prog.removeAttribute("value");
          text.textContent = msg.stage;
        }
      }
    }
  };

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", () => post({ type: "ready" }));
  } else {
    post({ type: "ready" });
  }
})();
