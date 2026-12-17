const isTauri = Boolean(window.__TAURI_INTERNALS__ || window.__TAURI__);
const tauriInvoke = async (cmd, args = {}) => {
  if (window.__TAURI__?.core?.invoke) {
    return window.__TAURI__.core.invoke(cmd, args);
  }
  if (window.__TAURI_INTERNALS__?.invoke) {
    return window.__TAURI_INTERNALS__.invoke(cmd, args);
  }
  throw new Error("Tauri runtime unavailable");
};

const state = {
  port: 17890,
  running: true,
  pairing: null,
  transports: null,
  logs: [],
};

const $ = (id) => document.getElementById(id);

function pushLog(line) {
  const ts = new Date().toLocaleTimeString("zh-CN", { hour12: false });
  state.logs.push(`[${ts}] ${line}`);
  if (state.logs.length > 160) state.logs.shift();
  const el = $("logs-view");
  if (el) {
    el.textContent = state.logs.join("\n");
    el.scrollTop = el.scrollHeight;
  }
}

function apiBase() {
  return `http://127.0.0.1:${state.port}`;
}

async function fetchJson(path, options = {}) {
  const res = await fetch(`${apiBase()}${path}`, {
    ...options,
    headers: {
      Accept: "application/json",
      ...(options.body ? { "Content-Type": "application/json" } : {}),
      ...(options.headers || {}),
    },
  });
  if (!res.ok) {
    throw new Error(`HTTP ${res.status}`);
  }
  if (res.status === 204) return null;
  return res.json();
}

function formatUptime(sec) {
  if (!sec && sec !== 0) return "--";
  const h = Math.floor(sec / 3600);
  const m = Math.floor((sec % 3600) / 60);
  const s = Math.floor(sec % 60);
  return h > 0 ? `${h}h ${m}m` : `${m}m ${s}s`;
}

async function refreshPairing() {
  try {
    let data;
    if (isTauri) {
      data = await tauriInvoke("create_pairing_session");
    } else {
      data = await fetchJson("/api/v1/pairing/session", { method: "POST" });
    }
    state.pairing = data;
    $("pairing-code").textContent = data.pairingCode || "------";
    if (data.qrSvg) {
      $("qr-container").innerHTML = data.qrSvg;
    } else {
      $("qr-container").textContent = `配对码: ${data.pairingCode}`;
    }
    updatePairingTtl();
    pushLog(`已刷新一次性配对码（首选通道: ${data.preferredTransport || "usb_adb"}）`);
  } catch (err) {
    pushLog(`刷新配对码失败: ${err.message}`);
  }
}

function updatePairingTtl() {
  const el = $("pairing-ttl");
  if (!state.pairing?.expiresAtMs) {
    el.textContent = "等待生成";
    return;
  }
  const remain = Math.max(0, Math.floor((state.pairing.expiresAtMs - Date.now()) / 1000));
  el.textContent = remain > 0 ? `剩余 ${remain} 秒有效` : "已过期，请点击刷新";
}

function renderTransports(t) {
  state.transports = t;
  const list = $("endpoints-list");
  if (!t?.endpoints?.length) {
    list.innerHTML = `<div class="muted">暂无可用通道</div>`;
    return;
  }
  list.innerHTML = t.endpoints
    .map((ep) => {
      const badge = ep.recommended
        ? `<span class="pill pill-ok">推荐</span>`
        : ep.available
          ? `<span class="pill">可用</span>`
          : `<span class="pill pill-warn">待连接</span>`;
      return `<div class="endpoint-item">
        <div>
          <div><strong>${ep.label}</strong> ${ep.secureContext ? '<span class="muted">(PWA/常亮可用)</span>' : ""}</div>
          <code>${ep.url}</code>
          ${ep.detail ? `<div class="muted">${ep.detail}</div>` : ""}
        </div>
        ${badge}
      </div>`;
    })
    .join("");
}

function renderAgents(agents) {
  const list = $("agents-list");
  if (!agents?.length) {
    list.innerHTML = `<div class="muted">未检测到已注册 Agent</div>`;
    return;
  }
  list.innerHTML = agents
    .map((a) => {
      const cls = a.connectionState === "connected" ? "pill-ok" : a.connectionState === "degraded" ? "pill-warn" : "pill-err";
      return `<div class="status-item">
        <div>
          <strong>${a.displayName}</strong> <span class="muted">${a.version || ""}</span>
          <div class="muted">活跃会话 ${a.activeSessionCount} · 待审批 ${a.pendingApprovalCount}${a.lastError ? ` · ${a.lastError}` : ""}</div>
        </div>
        <span class="pill ${cls}">${a.connectionState}</span>
      </div>`;
    })
    .join("");
}

function renderDevices(devices) {
  $("device-count").textContent = `${devices.filter((d) => !d.revoked).length} 台`;
  const list = $("devices-list");
  if (!devices.length) {
    list.innerHTML = `<div class="muted">暂无已授权平板，请在平板端输入上方 6 位配对码。</div>`;
    return;
  }
  list.innerHTML = devices
    .map(
      (d) => `<div class="device-item">
        <div>
          <strong>${d.deviceName}</strong> <span class="muted">(${d.platform})</span>
          <div class="muted">ID: ${d.deviceId.slice(0, 10)}... · ${d.revoked ? "已撤销" : "已授权"}</div>
        </div>
        ${
          d.revoked
            ? `<span class="pill pill-err">已撤销</span>`
            : `<button class="btn btn-danger" data-revoke="${d.deviceId}">撤销授权</button>`
        }
      </div>`,
    )
    .join("");

  list.querySelectorAll("[data-revoke]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const id = btn.getAttribute("data-revoke");
      try {
        await tauriInvoke("revoke_device", { deviceId: id }).catch(() =>
          fetchJson(`/api/v1/devices/${encodeURIComponent(id)}`, { method: "DELETE" }),
        );
        pushLog(`已撤销平板设备 ${id}`);
        pollState();
      } catch (err) {
        pushLog(`撤销失败: ${err.message}`);
      }
    });
  });
}

function renderMusic(music) {
  const card = $("music-card");
  const local = music.sourceApp === "cloudmusic.exe (local)";
  if (!music.connected) {
    card.textContent = local
      ? "已检测到网易云音乐，等待播放曲目。"
      : "未检测到网易云音乐，请启动客户端并播放歌曲。";
    return;
  }
  const title = document.createElement("strong");
  title.textContent = music.title || (music.songId ? `歌曲 ${music.songId}` : "未知曲目");
  const detail = document.createElement("div");
  detail.className = "muted";
  const source = local ? "本地播放日志 · 网易云原生控制" : "Windows SMTC";
  detail.textContent = `来源: ${source} · 状态: ${music.playbackState} · 歌词行: ${music.lyrics?.lines?.length || 0}`;
  card.replaceChildren(title, ` — ${music.artist || "未知歌手"}`, detail);
}

async function pollState() {
  try {
    if (isTauri) {
      const status = await tauriInvoke("get_desktop_status");
      state.running = status.running;
      state.port = status.port;
      $("chk-usb-only").checked = status.usbOnly;
      $("chk-autostart").checked = status.autostartEnabled;
      if (document.activeElement !== $("input-port")) {
        $("input-port").value = String(status.port);
      }
      if (Array.isArray(status.logs) && status.logs.length) {
        $("logs-view").textContent = status.logs.join("\n");
      }
      if (!status.running) {
        $("server-pill").textContent = "服务已停止";
        $("server-pill").className = "pill pill-err";
        $("btn-toggle-server").textContent = "启动服务";
        return;
      }
      $("server-pill").textContent = `运行中 · ${status.bind}:${status.port}`;
      $("server-pill").className = "pill pill-ok";
      $("btn-toggle-server").textContent = "停止服务";
      renderTransports(status.transports);
      renderDevices(status.devices || []);
      renderAgents(status.snapshot?.agents || []);
      const music = status.snapshot?.music;
      if (music) renderMusic(music);
      const metrics = status.snapshot?.system;
      if (metrics) {
        $("m-cpu").textContent = `${metrics.cpuUsagePercent.toFixed(1)}%`;
        $("m-mem").textContent = `${(metrics.memoryUsedMb / 1024).toFixed(1)}/${(metrics.memoryTotalMb / 1024).toFixed(0)} GB`;
        $("m-rss").textContent = `${metrics.serverRssMb.toFixed(1)} MB`;
        $("m-up").textContent = formatUptime(status.uptimeSeconds);
      }
      return;
    }

    const health = await fetchJson("/api/v1/health");
    $("server-pill").textContent = `运行中 · :${state.port}`;
    $("server-pill").className = "pill pill-ok";
    $("btn-toggle-server").textContent = "停止服务";

    const [transports, devices] = await Promise.all([
      fetchJson("/api/v1/transports"),
      fetchJson("/api/v1/devices").catch(() => []),
    ]);

    renderTransports(transports);
    renderDevices(devices);
    $("m-up").textContent = formatUptime(health.uptimeSeconds);
  } catch {
    $("server-pill").textContent = "服务已停止";
    $("server-pill").className = "pill pill-err";
    $("btn-toggle-server").textContent = "启动服务";
  }
}

$("theme-select").addEventListener("change", (e) => {
  document.body.setAttribute("data-theme", e.target.value);
  localStorage.setItem("luodesk_desktop_theme", e.target.value);
});

$("btn-refresh-pair").addEventListener("click", refreshPairing);

$("btn-usb-bind").addEventListener("click", async () => {
  try {
    const res = isTauri
      ? await tauriInvoke("bind_usb_adb")
      : await fetchJson("/api/v1/transports/usb/bind", { method: "POST" });
    renderTransports(res);
    pushLog(
      res.adbReverseActive
        ? `USB ADB 反向转发成功！已绑定设备: ${(res.adbDevices || []).join(", ")} -> 平板打开 http://127.0.0.1:${state.port}`
        : `USB ADB 绑定未激活（adbAvailable=${res.adbAvailable}, devices=${(res.adbDevices || []).length}）`,
    );
  } catch (err) {
    pushLog(`USB ADB 绑定失败: ${err.message}`);
  }
});

$("btn-toggle-server").addEventListener("click", async () => {
  if (!isTauri) {
    pushLog("当前处于浏览器预览模式，请在 Tauri 桌面端中启停本地服务。");
    return;
  }
  try {
    const res = await tauriInvoke(state.running ? "stop_server_cmd" : "start_server_cmd");
    state.running = res.running;
    pushLog(res.running ? "本地服务已启动" : "本地服务已停止");
    setTimeout(pollState, 350);
  } catch (err) {
    pushLog(`切换服务状态失败: ${err}`);
  }
});

$("btn-apply-net").addEventListener("click", async () => {
  if (!isTauri) return;
  const port = Number($("input-port").value) || 17890;
  const usbOnly = $("chk-usb-only").checked;
  try {
    await tauriInvoke("update_network_config", { port, usbOnly });
    state.port = port;
    pushLog(`已应用网络配置 (${usbOnly ? "127.0.0.1 仅 USB" : "0.0.0.0"}:${port}) 并重启服务`);
    setTimeout(() => {
      pollState();
      refreshPairing();
    }, 500);
  } catch (err) {
    pushLog(`更新网络配置失败: ${err}`);
  }
});

$("chk-autostart").addEventListener("change", async (e) => {
  if (!isTauri) return;
  try {
    await tauriInvoke("set_autostart", { enabled: e.target.checked });
    pushLog(e.target.checked ? "已开启 Windows 开机自启" : "已关闭 Windows 开机自启");
  } catch (err) {
    pushLog(`设置开机自启失败: ${err}`);
  }
});

$("btn-open-pwa").addEventListener("click", async () => {
  const message = $("preview-status");
  message.hidden = false;
  try {
    const url = isTauri ? await tauriInvoke("open_tablet_preview") : apiBase();
    if (!isTauri && !window.open(url, "_blank")) {
      throw new Error(`弹窗被拦截，请手动打开 ${url}`);
    }
    message.textContent = `已请求浏览器打开 ${url}`;
  } catch (err) {
    message.textContent = `预览失败：${err.message || err}`;
    pushLog(message.textContent);
  }
});

$("btn-copy-diag").addEventListener("click", async () => {
  const payload = JSON.stringify(
    {
      port: state.port,
      transports: state.transports,
      logs: state.logs.slice(-30),
    },
    null,
    2,
  );
  await navigator.clipboard.writeText(payload);
  pushLog("已复制诊断信息到剪贴板");
});

const savedTheme = localStorage.getItem("luodesk_desktop_theme");
if (savedTheme) {
  document.body.setAttribute("data-theme", savedTheme);
  $("theme-select").value = savedTheme;
}

pushLog("LuoDesk Windows 桌面管理端已就绪");
pollState().then(refreshPairing);
setInterval(pollState, 3000);
setInterval(updatePairingTtl, 1000);
