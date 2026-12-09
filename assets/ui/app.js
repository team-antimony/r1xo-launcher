// SPDX-License-Identifier: GPL-3.0-only
(() => {
  "use strict";

  const $ = (id) => document.getElementById(id);

  function post(msg) {
    if (window.ipc && typeof window.ipc.postMessage === "function") {
      window.ipc.postMessage(JSON.stringify(msg));
    }
  }

  // ---- Tabs ----
  document.querySelectorAll(".tab-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      const target = btn.dataset.tab;
      document.querySelectorAll(".tab-btn").forEach((b) => {
        const active = b.dataset.tab === target;
        b.classList.toggle("active", active);
        b.setAttribute("aria-selected", active ? "true" : "false");
      });
      document.querySelectorAll(".view").forEach((v) => {
        v.classList.toggle("active", v.id === `view-${target}`);
      });
    });
  });

  // ---- Profile Controls ----
  $("profile-select").addEventListener("change", (e) => {
    post({ type: "select_profile", name: e.target.value });
  });
  $("btn-new-profile").addEventListener("click", () => {
    $("profile-select-row").classList.add("hidden");
    $("profile-new-row").classList.remove("hidden");
    $("new-profile-input").value = "";
    $("new-profile-input").focus();
  });
  $("btn-cancel-profile").addEventListener("click", () => {
    $("profile-new-row").classList.add("hidden");
    $("profile-select-row").classList.remove("hidden");
  });
  $("btn-save-profile").addEventListener("click", () => {
    const name = $("new-profile-input").value.trim();
    if (name) post({ type: "create_profile", name });
    $("profile-new-row").classList.add("hidden");
    $("profile-select-row").classList.remove("hidden");
  });

  // ---- Game Directory ----
  $("btn-browse-game").addEventListener("click", () => post({ type: "pick_game_dir" }));
  $("btn-recheck-game").addEventListener("click", () => post({ type: "recheck_game" }));
  $("game-dir").addEventListener("change", (e) => {
    post({ type: "set_game_dir", path: e.target.value.trim() });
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
    "cfg-channel", "cfg-auto-client", "cfg-auto-server",
  ].forEach((id) => {
    $(id).addEventListener("change", emitConfigPatch);
  });

  // ---- Launch & Releases ----
  $("btn-play").addEventListener("click", () => post({ type: "launch_client" }));
  $("btn-host").addEventListener("click", () => post({ type: "launch_server" }));
  $("btn-check-updates").addEventListener("click", () => post({ type: "check_updates" }));
  $("btn-install-launcher").addEventListener("click", () => post({ type: "install_release", component: "launcher" }));
  $("btn-install-client").addEventListener("click", () => post({ type: "install_release", component: "client" }));
  $("btn-verify-client").addEventListener("click", () => post({ type: "verify_release", component: "client" }));
  $("btn-install-server").addEventListener("click", () => post({ type: "install_release", component: "server" }));
  $("btn-verify-server").addEventListener("click", () => post({ type: "verify_release", component: "server" }));
  $("btn-export-logs").addEventListener("click", () => post({ type: "export_support_logs" }));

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
  $("theme-accent").addEventListener("change", emitTheme);
  $("theme-rounding").addEventListener("input", (e) => {
    $("theme-rounding-val").textContent = `${e.target.value}px`;
  });
  $("theme-rounding").addEventListener("change", emitTheme);
  $("theme-density").addEventListener("change", emitTheme);
  $("btn-save-theme").addEventListener("click", () => {
    const id = $("theme-save-id").value.trim();
    if (id) post({ type: "save_custom_theme", id });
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

    installBtn.textContent = !rel.installed_version ? "Download" : rel.update_available ? "Update" : "Reinstall";
    installBtn.disabled = busy || !rel.latest_version;
    if (verifyBtn) {
      verifyBtn.disabled = busy || !rel.installed_version;
    }
  }

  function applyState(s) {
    $("hdr-version").textContent = `${s.version} (${s.channel})`;
    $("status-text").textContent = s.status_line || "Ready";
    $("status-dot").classList.toggle("busy", Boolean(s.busy || s.checking_updates));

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

    // Config
    const c = s.config || {};
    $("player-name").value = c.player_name || "";
    $("game-dir").value = c.game_dir || "";
    $("skip-intro").checked = Boolean(c.skip_intro);
    $("close-on-launch").checked = Boolean(c.close_on_launch);
    $("video-res").value = c.video_resolution || "";
    $("video-mode").value = c.video_window_mode || "";
    $("video-refresh").value = c.video_refresh || "";
    $("cfg-server").value = c.game_server || "auto";
    $("cfg-master").value = c.master || "";
    $("cfg-args").value = c.game_args || "";
    $("cfg-lang").value = c.lang || "";
    $("cfg-ui-theme").value = c.ui_theme || "";
    $("cfg-hide-unsupported").checked = c.ui_hide_unsupported !== false;
    $("cfg-input-raw").checked = c.input_raw !== false;
    $("cfg-input-gamepad").checked = c.input_gamepad !== false;
    $("cfg-disable-cef").checked = Boolean(c.client_disable_cef);
    $("cfg-steam").value = c.steam || "auto";
    $("cfg-steam-app-id").value = c.steam_app_id || "";
    $("cfg-steam-tcls").checked = c.steam_tcls !== false;
    $("cfg-discord").checked = Boolean(c.discord);
    $("cfg-discord-invite").checked = c.discord_invite !== false;

    // Prefs & Themes
    const p = s.prefs || {};
    $("cfg-channel").value = p.channel || "release";
    $("cfg-auto-client").checked = Boolean(p.auto_update_client);
    $("cfg-auto-server").checked = Boolean(p.auto_update_server);

    const themeSel = $("theme-select");
    themeSel.innerHTML = "";
    (s.themes || []).forEach((t) => {
      const opt = document.createElement("option");
      opt.value = t.id;
      opt.textContent = t.name;
      opt.selected = t.id === p.theme_id;
      themeSel.appendChild(opt);
    });
    $("theme-accent").value = p.accent_hex || "#2f80ff";
    const r = p.rounding != null ? p.rounding : 4;
    $("theme-rounding").value = r;
    $("theme-rounding-val").textContent = `${r}px`;
    $("theme-density").value = p.density || "comfortable";

    const warnBox = $("wcag-warnings");
    if (s.wcag_warnings && s.wcag_warnings.length > 0) {
      warnBox.textContent = "WCAG contrast warning: " + s.wcag_warnings.join(" | ");
      warnBox.classList.remove("hidden");
    } else {
      warnBox.classList.add("hidden");
    }

    // Detection badge
    const det = s.detection || {};
    const badge = $("detect-badge");
    badge.className = "badge " + (det.status === "verified" ? "badge-ok" : det.status === "rejected" ? "badge-bad" : "badge-warn");
    $("detect-text").textContent = det.label || "Unknown";
    badge.title = det.reason || det.exe_path || "";

    $("btn-play").disabled = Boolean(s.busy) || det.status !== "verified";
    $("btn-host").disabled = Boolean(s.busy) || !s.server_available;

    // Releases
    const rels = s.releases || {};
    if (rels.launcher) renderComponentRelease("launcher", rels.launcher, Boolean(s.busy));
    if (rels.client) renderComponentRelease("client", rels.client, Boolean(s.busy));
    if (rels.server) renderComponentRelease("server", rels.server, Boolean(s.busy));
    const anyUpdate = Boolean(
      (rels.launcher && rels.launcher.update_available) ||
      (rels.client && rels.client.update_available) ||
      (rels.server && rels.server.update_available)
    );
    $("upd-dot").classList.toggle("hidden", !anyUpdate);

    if (rels.master) {
      $("master-status").textContent = `Master (${rels.master.endpoint}): ${rels.master.status} | ${rels.master.reachable_servers}/${rels.master.listed_servers} servers reachable`;
    } else {
      $("master-status").textContent = s.checking_updates ? "Master: checking…" : "Master: unavailable";
    }
  }

  window.__r1xoReceive = (msg) => {
    if (!msg || !msg.type) return;
    if (msg.type === "state") {
      applyState(msg.data);
    } else if (msg.type === "log") {
      const box = $("log-output");
      box.textContent += (box.textContent ? "\n" : "") + msg.line;
      box.scrollTop = box.scrollHeight;
      $("status-text").textContent = msg.line;
    } else if (msg.type === "progress") {
      const prefix = msg.component === "launcher" ? "launcher" : msg.component === "server" ? "server" : "client";
      const prog = $(`rel-${prefix}-prog`);
      if (msg.stage === "Complete") {
        prog.classList.add("hidden");
      } else {
        prog.classList.remove("hidden");
        if (msg.total && msg.total > 0) {
          prog.value = Math.min(100, Math.round((msg.downloaded * 100) / msg.total));
        } else {
          prog.removeAttribute("value");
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
