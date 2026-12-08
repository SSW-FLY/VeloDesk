const { invoke, Channel } = window.__TAURI__.core;

let showTempPw = false;
let currentTempPw = "";
let lastHostState = null;
let telemetryTimer = null;
let hudIdleTimer = null;
let glCtx = null;
let glState = null;
let nativeRendererActive = false;
let nativeInputActive = false;
let casEnabled = true;
let scalingMode = "fit";
let vsyncSmooth = false;
let viewportResizeTimer = null;
let chromaMode = "yuv420";
let chromaPendingUntil = 0;
let lastDisplaysSig = "";
const DEFAULT_E2E_TITLE = "采集→解码 端到端估算（主机处理 + RTT/2 + 收包 + 解码），p50 / p99";

const $ = (id) => document.getElementById(id);

// --- WebGL2 GPU Renderer (Zero-Waste Dual-Plane NV12 BT.709 + BGRA Fallback) ---
function initWebGL(canvas) {
  const gl = canvas.getContext("webgl2", {
    alpha: false,
    antialias: false,
    desynchronized: true,
    powerPreference: "high-performance",
  });
  if (!gl) return null;

  const vsSrc = `#version 300 es
    in vec2 a_pos;
    out vec2 v_uv;
    void main() {
      v_uv = vec2((a_pos.x + 1.0) * 0.5, 1.0 - (a_pos.y + 1.0) * 0.5);
      gl_Position = vec4(a_pos, 0.0, 1.0);
    }`;

  // Hardware BT.709 NV12 (Studio or Full Range) -> crisp RGB on GPU
  const fsNv12Src = `#version 300 es
    precision highp float;
    uniform sampler2D u_texY;
    uniform sampler2D u_texUV;
    uniform float u_fullRange;
    in vec2 v_uv;
    out vec4 outColor;
    void main() {
      float yRaw = texture(u_texY, v_uv).r;
      vec2 uv = texture(u_texUV, v_uv).rg - vec2(0.5019608);
      vec3 rgb;
      if (u_fullRange > 0.5) {
        rgb = vec3(
          yRaw + 1.5748 * uv.y,
          yRaw - 0.187324 * uv.x - 0.468124 * uv.y,
          yRaw + 1.8556 * uv.x
        );
      } else {
        float y = (yRaw - 0.0627451) * 1.16438356;
        rgb = vec3(
          y + 1.79274107 * uv.y,
          y - 0.21324861 * uv.x - 0.53290933 * uv.y,
          y + 2.11240179 * uv.x
        );
      }
      outColor = vec4(clamp(rgb, 0.0, 1.0), 1.0);
    }`;

  // Fallback BGRA -> RGBA swizzle
  const fsBgraSrc = `#version 300 es
    precision mediump float;
    uniform sampler2D u_tex;
    in vec2 v_uv;
    out vec4 outColor;
    void main() {
      vec4 c = texture(u_tex, v_uv);
      outColor = vec4(c.b, c.g, c.r, 1.0);
    }`;

  const linkProg = (fsSrc) => {
    const compile = (type, src) => {
      const s = gl.createShader(type);
      gl.shaderSource(s, src);
      gl.compileShader(s);
      return s;
    };
    const prog = gl.createProgram();
    gl.attachShader(prog, compile(gl.VERTEX_SHADER, vsSrc));
    gl.attachShader(prog, compile(gl.FRAGMENT_SHADER, fsSrc));
    gl.linkProgram(prog);
    return prog;
  };

  const makeTex = () => {
    const t = gl.createTexture();
    gl.bindTexture(gl.TEXTURE_2D, t);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    return t;
  };

  const progNv12 = linkProg(fsNv12Src);
  const progBgra = linkProg(fsBgraSrc);

  const buf = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, buf);
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);

  const bindQuad = (prog) => {
    gl.useProgram(prog);
    const loc = gl.getAttribLocation(prog, "a_pos");
    gl.enableVertexAttribArray(loc);
    gl.vertexAttribPointer(loc, 2, gl.FLOAT, false, 0, 0);
  };
  bindQuad(progBgra);
  gl.uniform1i(gl.getUniformLocation(progBgra, "u_tex"), 0);
  bindQuad(progNv12);
  gl.uniform1i(gl.getUniformLocation(progNv12, "u_texY"), 0);
  gl.uniform1i(gl.getUniformLocation(progNv12, "u_texUV"), 1);
  const fullRangeLoc = gl.getUniformLocation(progNv12, "u_fullRange");
  gl.uniform1f(fullRangeLoc, 0.0);

  gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);

  glState = {
    progNv12,
    progBgra,
    fullRangeLoc,
    texY: makeTex(),
    texUV: makeTex(),
    texBgra: makeTex(),
    allocW: 0,
    allocH: 0,
    allocFmt: -1,
  };
  return gl;
}

function renderBgraFrame(rawBytes) {
  const bytes = rawBytes instanceof Uint8Array ? rawBytes : new Uint8Array(rawBytes);
  if (bytes.byteLength < 9) return;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const w = view.getUint16(0, false);
  const h = view.getUint16(2, false);
  const fmtRaw = bytes[4];
  const fullRange = (fmtRaw & 0x80) !== 0;
  const fmt = fmtRaw & 0x7f; // 0 = BGRA, 1 = NV12
  const pixels = bytes.subarray(5);

  const canvas = $("remote-canvas");
  if (!glCtx) glCtx = initWebGL(canvas);
  if (!glCtx || !glState) return;
  const gl = glCtx;
  const st = glState;

  if (canvas.width !== w || canvas.height !== h) {
    canvas.width = w;
    canvas.height = h;
    gl.viewport(0, 0, w, h);
  }

  const resized = st.allocW !== w || st.allocH !== h || st.allocFmt !== fmt;
  if (fmt === 1) {
    const yLen = w * h;
    const uvW = w >> 1;
    const uvH = h >> 1;
    const uvLen = uvW * uvH * 2;
    if (pixels.byteLength < yLen + uvLen) return;
    const yPlane = pixels.subarray(0, yLen);
    const uvPlane = pixels.subarray(yLen, yLen + uvLen);

    gl.useProgram(st.progNv12);
    gl.uniform1f(st.fullRangeLoc, fullRange ? 1.0 : 0.0);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, st.texY);
    if (resized) {
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.R8, w, h, 0, gl.RED, gl.UNSIGNED_BYTE, yPlane);
    } else {
      gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, w, h, gl.RED, gl.UNSIGNED_BYTE, yPlane);
    }

    gl.activeTexture(gl.TEXTURE1);
    gl.bindTexture(gl.TEXTURE_2D, st.texUV);
    if (resized) {
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RG8, uvW, uvH, 0, gl.RG, gl.UNSIGNED_BYTE, uvPlane);
    } else {
      gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, uvW, uvH, gl.RG, gl.UNSIGNED_BYTE, uvPlane);
    }
  } else {
    if (pixels.byteLength < w * h * 4) return;
    gl.useProgram(st.progBgra);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, st.texBgra);
    if (resized) {
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, w, h, 0, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
    } else {
      gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, w, h, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
    }
  }

  st.allocW = w;
  st.allocH = h;
  st.allocFmt = fmt;
  gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
}

// --- Toast Feedback ---
function toast(message, kind = "ok") {
  const host = $("toast-host");
  const el = document.createElement("div");
  el.className = `toast ${kind}`;
  el.textContent = message;
  host.appendChild(el);
  setTimeout(() => {
    el.classList.add("leaving");
    setTimeout(() => el.remove(), 200);
  }, 2400);
}

// --- Host State Polling ---
const QUALITY_LABEL = {
  ultra_smooth: "极速流畅",
  crisp_office: "高清办公",
  low_bandwidth: "省流模式",
};

async function refreshHostState() {
  try {
    const st = await invoke("get_host_state");
    lastHostState = st;
    $("my-device-id").textContent = st.device_id;
    currentTempPw = st.temp_password;
    $("my-temp-pw").textContent = showTempPw ? currentTempPw : "••••••";
    $("os-badge").textContent = st.os_name === "macos" ? "macOS" : "Windows";

    const permStatus = $("perm-pw-status");
    permStatus.textContent = st.has_permanent_password ? "已启用" : "未设置";
    permStatus.classList.toggle("on", st.has_permanent_password);
    $("btn-clear-perm-pw").classList.toggle("hidden", !st.has_permanent_password);
    $("quality-label").textContent = QUALITY_LABEL[st.quality_preset] || "—";

    const sessions = st.active_sessions || 0;
    $("host-session").classList.toggle("on", sessions > 0);
    $("host-session-text").textContent =
      sessions > 0 ? `${sessions} 个设备已连入这台电脑` : "当前无人连接";

    const dot = $("online-dot");
    const txt = $("online-text");
    if (st.online) {
      dot.classList.add("online");
      txt.textContent = "已上线 · 公网就绪";
    } else {
      dot.classList.remove("online");
      txt.textContent = st.last_error ? "信令重连中..." : "正在连接信令...";
    }

    if (!$("settings-drawer").classList.contains("open")) {
      $("input-signaling").value = st.signaling_url;
      $("input-stun").value = st.stun_server;
      $("select-quality").value = st.quality_preset;
    }

    const permBanner = $("perm-banner");
    if (st.os_name === "macos" && (!st.screen_permission || !st.accessibility_permission)) {
      permBanner.classList.remove("hidden");
    } else {
      permBanner.classList.add("hidden");
    }
  } catch (e) {
    console.error(e);
  }
}

// --- Recent Devices (LocalStorage) ---
function loadRecents() {
  try {
    return JSON.parse(localStorage.getItem("velodesk_recents") || "[]");
  } catch {
    return [];
  }
}

function saveRecent(id, alias) {
  const list = loadRecents().filter((r) => r.id !== id);
  list.unshift({ id, alias: alias || "常用设备" });
  localStorage.setItem("velodesk_recents", JSON.stringify(list.slice(0, 6)));
  renderRecents();
}

function removeRecent(id) {
  const list = loadRecents().filter((r) => r.id !== id);
  localStorage.setItem("velodesk_recents", JSON.stringify(list));
  renderRecents();
}

function fillRemoteForm(item) {
  $("remote-id").value = item.id;
  $("remote-alias").value = item.alias;
  $("remote-pw").focus();
}

function renderRecents() {
  const box = $("recent-list");
  const list = loadRecents();
  box.innerHTML = "";
  $("recent-count").textContent = list.length ? String(list.length) : "";

  if (!list.length) {
    const empty = document.createElement("p");
    empty.className = "recent-empty";
    empty.textContent = "连接成功过的设备会出现在这里。";
    box.appendChild(empty);
    return;
  }

  for (const item of list) {
    const el = document.createElement("div");
    el.className = "recent-item";

    const alias = document.createElement("span");
    alias.className = "recent-alias";
    alias.textContent = item.alias;

    const code = document.createElement("span");
    code.className = "recent-id";
    code.textContent = item.id;

    const go = document.createElement("button");
    go.className = "recent-go";
    go.title = "填入设备码";
    go.setAttribute("aria-label", `填入 ${item.alias} 的设备码`);
    go.innerHTML = '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12h14M13 6l6 6-6 6" /></svg>';
    go.onclick = (ev) => {
      ev.stopPropagation();
      fillRemoteForm(item);
    };

    const remove = document.createElement("button");
    remove.className = "recent-remove";
    remove.title = "从列表中移除";
    remove.setAttribute("aria-label", `移除 ${item.alias}`);
    remove.innerHTML = '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M6 6l12 12M18 6 6 18" /></svg>';
    remove.onclick = (ev) => {
      ev.stopPropagation();
      removeRecent(item.id);
    };

    el.append(alias, code, go, remove);
    el.onclick = () => fillRemoteForm(item);
    box.appendChild(el);
  }
}

// --- Settings Drawer ---
function setDrawerOpen(open) {
  if (open && lastHostState) {
    $("input-signaling").value = lastHostState.signaling_url;
    $("input-stun").value = lastHostState.stun_server;
    $("select-quality").value = lastHostState.quality_preset;
  }
  $("settings-drawer").classList.toggle("open", open);
  $("settings-backdrop").classList.toggle("open", open);
  $("settings-drawer").setAttribute("aria-hidden", String(!open));
  $("settings-backdrop").setAttribute("aria-hidden", String(!open));
  if (open) $("input-signaling").focus();
}

$("btn-open-settings").onclick = () => setDrawerOpen(true);
$("quality-summary").onclick = () => setDrawerOpen(true);
$("btn-close-settings").onclick = () => setDrawerOpen(false);
$("settings-backdrop").onclick = () => setDrawerOpen(false);
document.addEventListener("keydown", (ev) => {
  if (ev.key === "Escape" && $("settings-drawer").classList.contains("open")) {
    setDrawerOpen(false);
  }
});

// --- Device Code Formatting (9 digits -> "382 910 465") ---
const remoteIdInput = $("remote-id");
remoteIdInput.addEventListener("input", () => {
  const digits = remoteIdInput.value.replace(/\D/g, "").slice(0, 9);
  const groups = digits.match(/.{1,3}/g) || [];
  remoteIdInput.value = groups.join(" ");
  remoteIdInput.classList.remove("invalid");
  $("connect-error").textContent = "";
});

// --- Host Credential Actions ---
$("btn-copy-id").onclick = async () => {
  const code = $("my-device-id").textContent.trim();
  try {
    await navigator.clipboard.writeText(code);
    toast(`设备码已复制：${code}`);
  } catch {
    toast("复制失败，请手动选中设备码复制", "err");
  }
};

const EYE_OPEN =
  '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M2.5 12S6 5.5 12 5.5 21.5 12 21.5 12 18 18.5 12 18.5 2.5 12 2.5 12Z" /><circle cx="12" cy="12" r="3" /></svg>';
const EYE_OFF =
  '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 4l16 16" /><path d="M9.9 5.8A9.6 9.6 0 0 1 12 5.5c6 0 9.5 6.5 9.5 6.5a17 17 0 0 1-3.2 4.1M6.4 7.9A16.7 16.7 0 0 0 2.5 12s3.5 6.5 9.5 6.5c1.3 0 2.5-.3 3.6-.8" /><path d="M9.9 9.9a3 3 0 0 0 4.2 4.2" /></svg>';

function renderTempPw() {
  $("my-temp-pw").textContent = showTempPw ? currentTempPw : "••••••";
  const btn = $("btn-toggle-pw");
  btn.innerHTML = showTempPw ? EYE_OFF : EYE_OPEN;
  btn.title = showTempPw ? "隐藏临时密码" : "显示临时密码";
  btn.setAttribute("aria-label", btn.title);
}

$("btn-toggle-pw").onclick = () => {
  showTempPw = !showTempPw;
  renderTempPw();
};

$("btn-rotate-pw").onclick = async () => {
  try {
    currentTempPw = await invoke("rotate_temp_password");
    renderTempPw();
    toast("临时密码已更换");
  } catch (e) {
    toast(String(e), "err");
  }
};

$("btn-save-perm-pw").onclick = async () => {
  const input = $("input-perm-pw");
  const pw = input.value;
  if (!pw) {
    toast("请输入要设置的固定安全密码", "err");
    input.focus();
    return;
  }
  try {
    await invoke("set_permanent_password", { password: pw });
    input.value = "";
    await refreshHostState();
    toast("固定安全密码已生效");
  } catch (e) {
    toast(String(e), "err");
  }
};

$("btn-clear-perm-pw").onclick = async () => {
  try {
    await invoke("set_permanent_password", { password: "" });
    await refreshHostState();
    toast("已清除固定安全密码");
  } catch (e) {
    toast(String(e), "err");
  }
};

$("btn-save-server").onclick = async () => {
  try {
    await invoke("update_server_config", {
      signalingUrl: $("input-signaling").value.trim(),
      stunServer: $("input-stun").value.trim(),
      qualityPreset: $("select-quality").value,
    });
    await refreshHostState();
    setDrawerOpen(false);
    toast("服务器与画质设置已保存");
  } catch (e) {
    toast(String(e), "err");
  }
};

$("btn-grant-perm").onclick = async () => {
  try {
    await invoke("request_os_permissions");
  } catch (e) {
    toast(String(e), "err");
  }
  setTimeout(refreshHostState, 1500);
};

$("btn-clear-recent").onclick = () => {
  localStorage.removeItem("velodesk_recents");
  renderRecents();
  toast("常用设备已清空");
};

// --- Connect Flow ---
function setConnectLoading(loading) {
  const btn = $("btn-connect");
  btn.classList.toggle("is-loading", loading);
  btn.disabled = loading;
  btn.querySelector(".btn-label").textContent = loading ? "正在建立加密通道..." : "立即连接";
}

$("connect-form").addEventListener("submit", async (ev) => {
  ev.preventDefault();

  const id = remoteIdInput.value.trim();
  const pw = $("remote-pw").value;
  const alias = $("remote-alias").value.trim();
  const errEl = $("connect-error");
  errEl.textContent = "";

  if (id.replace(/\D/g, "").length !== 9) {
    remoteIdInput.classList.add("invalid");
    errEl.textContent = "请输入完整的 9 位设备码";
    remoteIdInput.focus();
    return;
  }

  const frameChannel = new Channel();
  frameChannel.onmessage = (raw) => renderBgraFrame(raw);

  setConnectLoading(true);
  try {
    const conn = await invoke("connect_remote", {
      targetDeviceId: id,
      password: pw,
      onFrame: frameChannel,
    });
    nativeRendererActive = Boolean(conn && conn.nativeRenderer);
    nativeInputActive = Boolean(conn && conn.nativeInput);
    $("hud-renderer").textContent = (conn && conn.rendererName) || "WebGL2";
    document.documentElement.classList.toggle("native-gpu", nativeRendererActive);
    document.body.classList.toggle("native-gpu", nativeRendererActive);
    $("viewport").classList.toggle("native-gpu", nativeRendererActive);

    saveRecent(id, alias);
    $("dashboard").classList.add("hidden");
    $("viewport").classList.remove("hidden");
    if (!nativeRendererActive) {
      $("remote-canvas").focus();
    }
    casEnabled = true;
    scalingMode = "fit";
    vsyncSmooth = false;
    chromaMode = "yuv420";
    lastDisplaysSig = "";
    $("hud-display-select").classList.add("hidden");
    $("hud-display-select").innerHTML = "";
    chromaPendingUntil = 0;
    updateCasButton();
    updateScaleButton();
    updateVsyncButton();
    updateChromaButton();
    if (nativeRendererActive) {
      invoke("set_cas_sharpness", { sharpness: 0.45 });
      invoke("set_vsync_smooth", { smooth: false });
    }
    sendViewportUpdate();
    wakeHud();

    telemetryTimer = setInterval(async () => {
      try {
        const [t, d] = await Promise.all([
          invoke("get_telemetry"),
          invoke("get_remote_displays"),
        ]);
        $("hud-route").textContent = t.connected ? t.route : "连接中断";
        $("hud-rtt").textContent = `${t.rtt_ms} ms`;
        if (t.latency_p50_ms > 0) {
          $("hud-e2e").textContent = `${t.latency_p50_ms.toFixed(0)} / ${t.latency_p99_ms.toFixed(0)} ms`;
          $("hud-e2e-metric").title =
            `采集→解码 p50 ${t.latency_p50_ms.toFixed(1)} ms / p99 ${t.latency_p99_ms.toFixed(1)} ms\n` +
            `主机 ${t.latency_host_ms.toFixed(1)} · 网络 ${t.latency_network_ms.toFixed(1)} · 解码 ${t.latency_decode_ms.toFixed(1)} ms`;
        } else {
          $("hud-e2e").textContent = "—";
          $("hud-e2e-metric").title = DEFAULT_E2E_TITLE;
        }
        $("hud-fps").textContent = `${t.fps.toFixed(0)} fps`;
        $("hud-bitrate").textContent = `${t.bitrate_mbps.toFixed(1)} Mbps`;
        $("hud-res").textContent = t.width && t.height ? `${t.width}×${t.height}` : "—";
        $("hud-codec").textContent = t.codec;
        const reportedChroma = t.chroma || "4:2:0";
        $("hud-chroma").textContent = reportedChroma;
        if (t.width && t.height && Date.now() >= chromaPendingUntil) {
          const actualKey =
            reportedChroma === "4:4:4"
              ? "yuv444"
              : reportedChroma === "4:2:2 10b"
                ? "yuv422_10"
                : reportedChroma === "10-bit"
                  ? "p010"
                  : "yuv420";
          if (actualKey !== chromaMode) {
            chromaMode = actualKey;
            updateChromaButton();
          }
        }
        const dropped = t.dropped_frames || 0;
        $("hud-drop").textContent = String(dropped);
        $("hud-drop-metric").classList.toggle("hidden", dropped === 0);
        $("hud-bar").dataset.quality =
          !t.connected || t.rtt_ms > 160 ? "bad" : t.rtt_ms > 70 ? "warn" : "good";
        updateDisplaySelector(d);
      } catch (e) {
        console.error(e);
      }
    }, 1000);
  } catch (e) {
    errEl.textContent = String(e);
  } finally {
    setConnectLoading(false);
  }
});

$("btn-disconnect").onclick = async () => {
  releaseAllPressedKeys();
  if (telemetryTimer) clearInterval(telemetryTimer);
  telemetryTimer = null;
  if (hudIdleTimer) clearTimeout(hudIdleTimer);
  hudIdleTimer = null;
  if (viewportResizeTimer) clearTimeout(viewportResizeTimer);
  viewportResizeTimer = null;
  await invoke("disconnect_remote");
  nativeRendererActive = false;
  nativeInputActive = false;
  document.documentElement.classList.remove("native-gpu");
  document.body.classList.remove("native-gpu");
  $("viewport").classList.remove("native-gpu");
  $("viewport").classList.add("hidden");
  $("dashboard").classList.remove("hidden");
  $("hud-bar").classList.remove("idle");
};

function updateCasButton() {
  const btn = $("btn-cas");
  if (!btn) return;
  btn.textContent = casEnabled ? "锐化: 开" : "锐化: 关";
  btn.classList.toggle("active", casEnabled);
}

function updateScaleButton() {
  const btn = $("btn-scale");
  if (!btn) return;
  const isFit = scalingMode === "fit";
  btn.textContent = isFit ? "画面: 适配" : "画面: 原生";
  btn.classList.toggle("active", isFit);
}

function updateVsyncButton() {
  const btn = $("btn-vsync");
  if (!btn) return;
  btn.textContent = vsyncSmooth ? "平滑: 丝滑" : "平滑: 极速";
  btn.classList.toggle("active", vsyncSmooth);
}

function sendViewportUpdate() {
  if (!isViewportActive()) return;
  const dpr = window.devicePixelRatio || 1;
  const width = Math.max(320, Math.min(7680, Math.round(window.innerWidth * dpr)));
  const height = Math.max(240, Math.min(4320, Math.round(window.innerHeight * dpr)));
  const scaleFactorX100 = Math.max(100, Math.min(400, Math.round(dpr * 100)));
  invoke("update_viewport", {
    width,
    height,
    scaleFactorX100,
    scalingMode,
    maxFps: 120,
  }).catch((e) => console.error(e));
}

function scheduleViewportUpdate() {
  if (!isViewportActive()) return;
  if (viewportResizeTimer) clearTimeout(viewportResizeTimer);
  viewportResizeTimer = setTimeout(() => {
    viewportResizeTimer = null;
    sendViewportUpdate();
  }, 300);
}

const CHROMA_CYCLE = [
  { key: "yuv420", label: "4:2:0", desc: "标准 4:2:0" },
  { key: "p010", label: "10-bit", desc: "10-bit P010 HDR/广色深" },
  { key: "yuv422_10", label: "4:2:2 10b", desc: "4:2:2 10-bit 硬件高色度 (Apple Silicon)" },
  { key: "yuv444", label: "4:4:4", desc: "4:4:4 无损色度 (极清文本)" },
];

function updateChromaButton() {
  const btn = $("btn-chroma");
  if (!btn) return;
  const item = CHROMA_CYCLE.find((c) => c.key === chromaMode) || CHROMA_CYCLE[0];
  btn.textContent = `色彩: ${item.label}`;
  btn.classList.toggle("active", chromaMode !== "yuv420");
}

function updateDisplaySelector(state) {
  const sel = $("hud-display-select");
  if (!sel || !state || !Array.isArray(state.displays)) return;
  if (state.displays.length < 2) {
    if (!sel.classList.contains("hidden")) {
      sel.classList.add("hidden");
      syncHudBounds(!$("hud-bar").classList.contains("idle"));
    }
    return;
  }
  const sig = `${state.active_display_id}:${state.displays
    .map((d) => `${d.id}_${d.width}x${d.height}_${d.is_primary}`)
    .join(",")}`;
  if (sig === lastDisplaysSig) return;
  lastDisplaysSig = sig;

  sel.innerHTML = "";
  state.displays.forEach((d, idx) => {
    const opt = document.createElement("option");
    opt.value = String(d.id);
    const tag = d.is_primary ? "主屏" : `屏幕 ${idx + 1}`;
    opt.textContent = `${tag} ${d.width}×${d.height}`;
    sel.appendChild(opt);
  });
  sel.value = String(state.active_display_id);
  sel.classList.remove("hidden");
  syncHudBounds(!$("hud-bar").classList.contains("idle"));
}

$("hud-display-select").onchange = async (ev) => {
  const id = Number(ev.target.value);
  if (!Number.isFinite(id)) return;
  try {
    await invoke("select_remote_display", { displayId: id });
    toast("已切换远程显示器");
  } catch (e) {
    toast(String(e), "err");
  }
};

$("btn-chroma").onclick = async () => {
  const idx = CHROMA_CYCLE.findIndex((c) => c.key === chromaMode);
  const next = CHROMA_CYCLE[(idx + 1) % CHROMA_CYCLE.length];
  chromaMode = next.key;
  chromaPendingUntil = Date.now() + 2500;
  updateChromaButton();
  try {
    await invoke("set_remote_chroma", { chroma: chromaMode });
    toast(`色彩模式已请求：${next.desc}`);
  } catch (e) {
    toast(String(e), "err");
  }
};

$("btn-scale").onclick = () => {
  scalingMode = scalingMode === "fit" ? "native" : "fit";
  updateScaleButton();
  sendViewportUpdate();
  toast(scalingMode === "fit" ? "画面已切换：适配窗口 1:1 像素" : "画面已切换：原生分辨率");
};

$("btn-cas").onclick = () => {
  casEnabled = !casEnabled;
  updateCasButton();
  if (nativeRendererActive) {
    invoke("set_cas_sharpness", { sharpness: casEnabled ? 0.45 : 0.0 });
  }
};

$("btn-vsync").onclick = () => {
  vsyncSmooth = !vsyncSmooth;
  updateVsyncButton();
  if (nativeRendererActive) {
    invoke("set_vsync_smooth", { smooth: vsyncSmooth });
  }
  toast(vsyncSmooth ? "呈现模式：丝滑 VSync 帧步调" : "呈现模式：极速低延迟");
};

function syncHudBounds(visible) {
  if (!nativeRendererActive) return;
  const hud = $("hud-bar");
  const r = hud.getBoundingClientRect();
  const dpr = window.devicePixelRatio || 1;
  // Pass physical px on Windows (Win32 client coords) and logical pts on macOS (AppKit pts).
  const scale = lastHostState && lastHostState.os_name === "windows" ? dpr : 1;
  invoke("set_hud_bounds", {
    x: r.left * scale,
    y: r.top * scale,
    width: r.width * scale,
    height: r.height * scale,
    visible: Boolean(visible),
  });
}

window.addEventListener("resize", () => {
  if (!isViewportActive()) return;
  if (nativeRendererActive) {
    syncHudBounds(!$("hud-bar").classList.contains("idle"));
  }
  scheduleViewportUpdate();
});

function watchDprChange() {
  if (!window.matchMedia) return;
  const mq = window.matchMedia(`(resolution: ${window.devicePixelRatio || 1}dppx)`);
  const onChange = () => {
    if (isViewportActive()) {
      if (nativeRendererActive) {
        syncHudBounds(!$("hud-bar").classList.contains("idle"));
      }
      scheduleViewportUpdate();
    }
    watchDprChange();
  };
  if (mq.addEventListener) {
    mq.addEventListener("change", onChange, { once: true });
  }
}
watchDprChange();

$("btn-cad").onclick = () => {
  invoke("send_special_action", { action: "ctrl_alt_del" });
  $("remote-canvas").focus();
};

$("btn-fullscreen").onclick = () => {
  if (!document.fullscreenElement) {
    document.documentElement.requestFullscreen();
  } else {
    document.exitFullscreen();
  }
  $("remote-canvas").focus();
};

document.addEventListener("fullscreenchange", () => {
  $("btn-fullscreen").textContent = document.fullscreenElement ? "退出全屏" : "全屏";
  if (isViewportActive()) {
    if (nativeRendererActive) {
      syncHudBounds(!$("hud-bar").classList.contains("idle"));
    }
    scheduleViewportUpdate();
  }
});

// --- HUD Auto-Hide: 静止 3.5 秒后淡出，移动鼠标即恢复 ---
function wakeHud() {
  const hud = $("hud-bar");
  hud.classList.remove("idle");
  syncHudBounds(true);
  if (hudIdleTimer) clearTimeout(hudIdleTimer);
  hudIdleTimer = setTimeout(() => {
    hud.classList.add("idle");
    syncHudBounds(false);
  }, 3500);
}

// --- Browser KeyboardEvent.code -> USB HID Usage ID ---
const CODE_TO_HID = {
  KeyA: 0x04, KeyB: 0x05, KeyC: 0x06, KeyD: 0x07, KeyE: 0x08, KeyF: 0x09,
  KeyG: 0x0a, KeyH: 0x0b, KeyI: 0x0c, KeyJ: 0x0d, KeyK: 0x0e, KeyL: 0x0f,
  KeyM: 0x10, KeyN: 0x11, KeyO: 0x12, KeyP: 0x13, KeyQ: 0x14, KeyR: 0x15,
  KeyS: 0x16, KeyT: 0x17, KeyU: 0x18, KeyV: 0x19, KeyW: 0x1a, KeyX: 0x1b,
  KeyY: 0x1c, KeyZ: 0x1d,
  Digit1: 0x1e, Digit2: 0x1f, Digit3: 0x20, Digit4: 0x21, Digit5: 0x22,
  Digit6: 0x23, Digit7: 0x24, Digit8: 0x25, Digit9: 0x26, Digit0: 0x27,
  Enter: 0x28, Escape: 0x29, Backspace: 0x2a, Tab: 0x2b, Space: 0x2c,
  Minus: 0x2d, Equal: 0x2e, BracketLeft: 0x2f, BracketRight: 0x30, Backslash: 0x31,
  Semicolon: 0x33, Quote: 0x34, Backquote: 0x35, Comma: 0x36, Period: 0x37, Slash: 0x38,
  CapsLock: 0x39,
  F1: 0x3a, F2: 0x3b, F3: 0x3c, F4: 0x3d, F5: 0x3e, F6: 0x3f,
  F7: 0x40, F8: 0x41, F9: 0x42, F10: 0x43, F11: 0x44, F12: 0x45,
  Insert: 0x49, Home: 0x4a, PageUp: 0x4b, Delete: 0x4c, End: 0x4d, PageDown: 0x4e,
  ArrowRight: 0x4f, ArrowLeft: 0x50, ArrowDown: 0x51, ArrowUp: 0x52,
  ControlLeft: 0xe0, ShiftLeft: 0xe1, AltLeft: 0xe2, MetaLeft: 0xe3,
  ControlRight: 0xe4, ShiftRight: 0xe5, AltRight: 0xe6, MetaRight: 0xe7,
};

const MODIFIER_CODES = new Set([
  "ControlLeft", "ControlRight",
  "ShiftLeft", "ShiftRight",
  "AltLeft", "AltRight",
  "MetaLeft", "MetaRight",
]);

const pressedKeys = new Map();        // code -> hid
const metaPendingRelease = new Map(); // non-modifier keys pressed while Meta held (macOS drops keyup)

function isViewportActive() {
  return !$("viewport").classList.contains("hidden");
}

function releaseAllPressedKeys() {
  for (const [code, hid] of pressedKeys.entries()) {
    if (!MODIFIER_CODES.has(code)) {
      invoke("send_key_event", { scancode: hid, pressed: false, modifiers: 0 });
    }
  }
  for (const [code, hid] of pressedKeys.entries()) {
    if (MODIFIER_CODES.has(code)) {
      invoke("send_key_event", { scancode: hid, pressed: false, modifiers: 0 });
    }
  }
  pressedKeys.clear();
  metaPendingRelease.clear();
}

function flushMetaPendingKeys(exceptCode, modMask) {
  for (const [code, hid] of Array.from(metaPendingRelease.entries())) {
    if (code === exceptCode) continue;
    metaPendingRelease.delete(code);
    pressedKeys.delete(code);
    invoke("send_key_event", { scancode: hid, pressed: false, modifiers: modMask });
  }
}

function getModMask(ev) {
  return (
    (ev.shiftKey ? 1 : 0) |
    (ev.ctrlKey ? 2 : 0) |
    (ev.altKey ? 4 : 0) |
    (ev.metaKey ? 8 : 0)
  );
}

// --- Letterbox-Aware Coordinate Mapping (object-fit: contain) ---
function getVideoContentRect(el) {
  const rect = el.getBoundingClientRect();
  if (!el.width || !el.height || !rect.width || !rect.height) {
    return rect;
  }
  const videoAspect = el.width / el.height;
  const elemAspect = rect.width / rect.height;
  let drawW, drawH, offsetX, offsetY;
  if (videoAspect > elemAspect) {
    drawW = rect.width;
    drawH = rect.width / videoAspect;
    offsetX = 0;
    offsetY = (rect.height - drawH) / 2;
  } else {
    drawH = rect.height;
    drawW = rect.height * videoAspect;
    offsetX = (rect.width - drawW) / 2;
    offsetY = 0;
  }
  return {
    left: rect.left + offsetX,
    top: rect.top + offsetY,
    width: drawW,
    height: drawH,
  };
}

// --- P0 Mouse / Smooth Scroll / Keyboard Forwarding (DOM fallback when native OS input is inactive) ---
const canvas = $("remote-canvas");
document.addEventListener("mousemove", (ev) => {
  if (isViewportActive() && ev.clientY <= 40) wakeHud();
});
canvas.addEventListener("mousemove", (ev) => {
  if (nativeInputActive) return;
  if (ev.clientY <= 36) wakeHud();
  const rect = getVideoContentRect(canvas);
  const xNorm = Math.max(0, Math.min(65535, Math.round(((ev.clientX - rect.left) / rect.width) * 65535)));
  const yNorm = Math.max(0, Math.min(65535, Math.round(((ev.clientY - rect.top) / rect.height) * 65535)));
  invoke("send_mouse_abs", { xNorm, yNorm });
});
canvas.addEventListener("mousedown", (ev) => {
  if (nativeInputActive) return;
  ev.preventDefault();
  canvas.focus();
  invoke("send_mouse_button", { button: ev.button + 1, pressed: true });
});
canvas.addEventListener("mouseup", (ev) => {
  if (nativeInputActive) return;
  ev.preventDefault();
  invoke("send_mouse_button", { button: ev.button + 1, pressed: false });
});
canvas.addEventListener("contextmenu", (ev) => ev.preventDefault());
canvas.addEventListener("wheel", (ev) => {
  if (nativeInputActive) return;
  ev.preventDefault();
  const smooth = ev.deltaMode === 0;
  invoke("send_mouse_wheel", {
    dx: Math.round(-ev.deltaX),
    dy: Math.round(-ev.deltaY),
    smooth,
  });
}, { passive: false });
window.addEventListener("keydown", (ev) => {
  if (!isViewportActive()) return;
  if (nativeInputActive) {
    // Native NSEvent / WM_INPUT already forwards keys at <0.05ms; prevent browser defaults only.
    ev.preventDefault();
    return;
  }
  const hid = CODE_TO_HID[ev.code];
  if (!hid) return;
  ev.preventDefault();
  if (ev.repeat && MODIFIER_CODES.has(ev.code)) return;

  const mods = getModMask(ev);
  if (ev.metaKey && !MODIFIER_CODES.has(ev.code)) {
    // macOS WebView omits keyup while Command is held: cleanly release previous chord keys
    // (or re-arm the same key on a fresh non-repeat tap like Cmd+V, Cmd+V).
    flushMetaPendingKeys(ev.repeat ? ev.code : null, mods);
    metaPendingRelease.set(ev.code, hid);
  }
  pressedKeys.set(ev.code, hid);
  invoke("send_key_event", { scancode: hid, pressed: true, modifiers: mods });
});

window.addEventListener("keyup", (ev) => {
  if (!isViewportActive()) return;
  if (nativeInputActive) {
    ev.preventDefault();
    return;
  }
  const hid = CODE_TO_HID[ev.code];
  if (!hid) return;
  ev.preventDefault();

  const mods = getModMask(ev);
  if (ev.code === "MetaLeft" || ev.code === "MetaRight") {
    // Release any keys whose keyup was suppressed while Command was held BEFORE releasing Meta.
    flushMetaPendingKeys(null, mods | 8);
  } else {
    metaPendingRelease.delete(ev.code);
  }
  pressedKeys.delete(ev.code);
  invoke("send_key_event", { scancode: hid, pressed: false, modifiers: mods });
});

window.addEventListener("blur", () => {
  if (isViewportActive()) releaseAllPressedKeys();
});

document.addEventListener("visibilitychange", () => {
  if (document.hidden && isViewportActive()) releaseAllPressedKeys();
});

window.addEventListener("focus", () => {
  if (isViewportActive()) {
    canvas.focus();
    invoke("sync_clipboard_now");
  }
});

for (const evtName of ["copy", "cut", "paste"]) {
  document.addEventListener(evtName, (ev) => {
    if (isViewportActive()) ev.preventDefault();
  });
}

// HUD 本身也要能唤醒（鼠标移到状态条上时不能消失）
$("hud-bar").addEventListener("mousemove", wakeHud);

renderRecents();
refreshHostState();
setInterval(refreshHostState, 2500);
