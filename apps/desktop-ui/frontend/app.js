const { invoke, Channel } = window.__TAURI__.core;

let showTempPw = false;
let currentTempPw = "";
let telemetryTimer = null;
let glCtx = null;
let glTex = null;

// --- WebGL2 Zero-Copy BGRA->RGBA GPU Renderer ---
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
  // Hardware BGRA -> RGBA swizzle directly on GPU (zero CPU byte swapping!)
  const fsSrc = `#version 300 es
    precision mediump float;
    uniform sampler2D u_tex;
    in vec2 v_uv;
    out vec4 outColor;
    void main() {
      vec4 c = texture(u_tex, v_uv);
      outColor = vec4(c.b, c.g, c.r, 1.0);
    }`;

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
  gl.useProgram(prog);

  const buf = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, buf);
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);
  const loc = gl.getAttribLocation(prog, "a_pos");
  gl.enableVertexAttribArray(loc);
  gl.vertexAttribPointer(loc, 2, gl.FLOAT, false, 0, 0);

  glTex = gl.createTexture();
  gl.bindTexture(gl.TEXTURE_2D, glTex);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  return gl;
}

function renderBgraFrame(rawBytes) {
  const bytes = rawBytes instanceof Uint8Array ? rawBytes : new Uint8Array(rawBytes);
  if (bytes.byteLength < 8) return;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const w = view.getUint16(0, false);
  const h = view.getUint16(2, false);
  const pixels = bytes.subarray(4);
  if (pixels.byteLength < w * h * 4) return;

  const canvas = document.getElementById("remote-canvas");
  if (!glCtx) glCtx = initWebGL(canvas);
  if (!glCtx) return;

  if (canvas.width !== w || canvas.height !== h) {
    canvas.width = w;
    canvas.height = h;
    glCtx.viewport(0, 0, w, h);
  }
  glCtx.bindTexture(glCtx.TEXTURE_2D, glTex);
  glCtx.texImage2D(glCtx.TEXTURE_2D, 0, glCtx.RGBA, w, h, 0, glCtx.RGBA, glCtx.UNSIGNED_BYTE, pixels);
  glCtx.drawArrays(glCtx.TRIANGLE_STRIP, 0, 4);
}

// --- Host State Polling ---
async function refreshHostState() {
  try {
    const st = await invoke("get_host_state");
    document.getElementById("my-device-id").textContent = st.device_id;
    currentTempPw = st.temp_password;
    document.getElementById("my-temp-pw").textContent = showTempPw ? currentTempPw : "••••••";
    document.getElementById("os-badge").textContent = st.os_name === "macos" ? "macOS" : "Windows";
    document.getElementById("perm-pw-status").textContent = st.has_permanent_password
      ? "已启用 (锁屏可连)"
      : "未设置";

    const dot = document.getElementById("online-dot");
    const txt = document.getElementById("online-text");
    if (st.online) {
      dot.classList.add("online");
      txt.textContent = "已上线 · 公网就绪";
    } else {
      dot.classList.remove("online");
      txt.textContent = st.last_error ? "信令重连中..." : "正在连接信令...";
    }

    const sigEl = document.getElementById("input-signaling");
    if (!sigEl.value) {
      sigEl.value = st.signaling_url;
      document.getElementById("input-stun").value = st.stun_server;
      document.getElementById("select-quality").value = st.quality_preset;
    }

    const permBanner = document.getElementById("perm-banner");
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

function renderRecents() {
  const box = document.getElementById("recent-list");
  const list = loadRecents();
  if (!list.length) {
    box.innerHTML = '<span class="muted">暂无连接记录</span>';
    return;
  }
  box.innerHTML = "";
  for (const item of list) {
    const el = document.createElement("div");
    el.className = "recent-item";
    el.innerHTML = `<div><strong>${item.alias}</strong><div class="muted">${item.id}</div></div><span class="badge accent">填入</span>`;
    el.onclick = () => {
      document.getElementById("remote-id").value = item.id;
      document.getElementById("remote-alias").value = item.alias;
      document.getElementById("remote-pw").focus();
    };
    box.appendChild(el);
  }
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
  ArrowRight: 0x4f, ArrowLeft: 0x50, ArrowDown: 0x51, ArrowUp: 0x52,
  ControlLeft: 0xe0, ShiftLeft: 0xe1, AltLeft: 0xe2, MetaLeft: 0xe3,
  ControlRight: 0xe4, ShiftRight: 0xe5, AltRight: 0xe6, MetaRight: 0xe7,
};

function getModMask(ev) {
  return (
    (ev.shiftKey ? 1 : 0) |
    (ev.ctrlKey ? 2 : 0) |
    (ev.altKey ? 4 : 0) |
    (ev.metaKey ? 8 : 0)
  );
}

// --- Wire Up UI Events ---
document.getElementById("btn-copy-id").onclick = () => {
  navigator.clipboard.writeText(document.getElementById("my-device-id").textContent);
};

document.getElementById("btn-toggle-pw").onclick = (e) => {
  showTempPw = !showTempPw;
  e.target.textContent = showTempPw ? "隐藏" : "显示";
  document.getElementById("my-temp-pw").textContent = showTempPw ? currentTempPw : "••••••";
};

document.getElementById("btn-rotate-pw").onclick = async () => {
  currentTempPw = await invoke("rotate_temp_password");
  document.getElementById("my-temp-pw").textContent = showTempPw ? currentTempPw : "••••••";
};

document.getElementById("btn-save-perm-pw").onclick = async () => {
  const pw = document.getElementById("input-perm-pw").value;
  await invoke("set_permanent_password", { password: pw });
  document.getElementById("input-perm-pw").value = "";
  refreshHostState();
};

document.getElementById("btn-save-server").onclick = async () => {
  await invoke("update_server_config", {
    signalingUrl: document.getElementById("input-signaling").value.trim(),
    stunServer: document.getElementById("input-stun").value.trim(),
    qualityPreset: document.getElementById("select-quality").value,
  });
  refreshHostState();
};

document.getElementById("btn-grant-perm").onclick = async () => {
  await invoke("request_os_permissions");
  setTimeout(refreshHostState, 1500);
};

document.getElementById("btn-clear-recent").onclick = () => {
  localStorage.removeItem("velodesk_recents");
  renderRecents();
};

document.getElementById("btn-connect").onclick = async () => {
  const id = document.getElementById("remote-id").value.trim();
  const pw = document.getElementById("remote-pw").value;
  const alias = document.getElementById("remote-alias").value.trim();
  const errEl = document.getElementById("connect-error");
  errEl.textContent = "";

  const frameChannel = new Channel();
  frameChannel.onmessage = (raw) => renderBgraFrame(raw);

  try {
    await invoke("connect_remote", {
      targetDeviceId: id,
      password: pw,
      onFrame: frameChannel,
    });
    saveRecent(id, alias);
    document.getElementById("dashboard").classList.add("hidden");
    document.getElementById("viewport").classList.remove("hidden");
    document.getElementById("remote-canvas").focus();

    telemetryTimer = setInterval(async () => {
      const t = await invoke("get_telemetry");
      document.getElementById("hud-route").textContent = t.route;
      document.getElementById("hud-rtt").textContent = `${t.rtt_ms} ms`;
      document.getElementById("hud-fps").textContent = `${t.fps.toFixed(0)} fps`;
      document.getElementById("hud-bitrate").textContent = `${t.bitrate_mbps.toFixed(1)} Mbps`;
      document.getElementById("hud-codec").textContent = t.codec;
    }, 1000);
  } catch (e) {
    errEl.textContent = String(e);
  }
};

document.getElementById("btn-disconnect").onclick = async () => {
  if (telemetryTimer) clearInterval(telemetryTimer);
  await invoke("disconnect_remote");
  document.getElementById("viewport").classList.add("hidden");
  document.getElementById("dashboard").classList.remove("hidden");
};

document.getElementById("btn-cad").onclick = () =>
  invoke("send_special_action", { action: "ctrl_alt_del" });

document.getElementById("btn-fullscreen").onclick = () => {
  if (!document.fullscreenElement) {
    document.documentElement.requestFullscreen();
  } else {
    document.exitFullscreen();
  }
};

// --- P0 Mouse / Smooth Scroll / Keyboard Forwarding ---
const canvas = document.getElementById("remote-canvas");
canvas.addEventListener("mousemove", (ev) => {
  const rect = canvas.getBoundingClientRect();
  const xNorm = Math.max(0, Math.min(65535, Math.round(((ev.clientX - rect.left) / rect.width) * 65535)));
  const yNorm = Math.max(0, Math.min(65535, Math.round(((ev.clientY - rect.top) / rect.height) * 65535)));
  invoke("send_mouse_abs", { xNorm, yNorm });
});
canvas.addEventListener("mousedown", (ev) => {
  ev.preventDefault();
  canvas.focus();
  invoke("send_mouse_button", { button: ev.button + 1, pressed: true });
});
canvas.addEventListener("mouseup", (ev) => {
  ev.preventDefault();
  invoke("send_mouse_button", { button: ev.button + 1, pressed: false });
});
canvas.addEventListener("contextmenu", (ev) => ev.preventDefault());
canvas.addEventListener("wheel", (ev) => {
  ev.preventDefault();
  const smooth = ev.deltaMode === 0;
  invoke("send_mouse_wheel", {
    dx: Math.round(-ev.deltaX),
    dy: Math.round(-ev.deltaY),
    smooth,
  });
}, { passive: false });
canvas.addEventListener("keydown", (ev) => {
  const hid = CODE_TO_HID[ev.code];
  if (hid) {
    ev.preventDefault();
    invoke("send_key_event", { scancode: hid, pressed: true, modifiers: getModMask(ev) });
  }
});
canvas.addEventListener("keyup", (ev) => {
  const hid = CODE_TO_HID[ev.code];
  if (hid) {
    ev.preventDefault();
    invoke("send_key_event", { scancode: hid, pressed: false, modifiers: getModMask(ev) });
  }
});

renderRecents();
refreshHostState();
setInterval(refreshHostState, 2500);
