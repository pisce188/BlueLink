/**
 * BlueLink 前端逻辑（无框架，原生 JS）
 *
 * 运行环境：
 *  - Tauri：通过 window.__TAURI__.core.invoke 调用 Rust 后端
 *  - 浏览器预览：自动降级为 mock，便于不装 Rust 也能看界面
 */
(() => {
  "use strict";

  const $ = (id) => document.getElementById(id);
  const TAURI = window.__TAURI__;
  // 目录策略变更（改为 exe 同级的 BlueLink/）后清掉旧偏好，避免继续指向用户主目录
if (localStorage.getItem("bl.dirVer") !== "2") {
  localStorage.removeItem("bl.downloadDir");
  localStorage.setItem("bl.dirVer", "2");
}

const IS_TAURI = !!(TAURI && TAURI.core && TAURI.core.invoke);
  const CHUNK_SIZE = 16 * 1024; // 与 Rust protocol::FILE_CHUNK_SIZE 保持一致；越小输入越跟手

  // ============ 状态 ============
  const state = {
    nickname: localStorage.getItem("bl.nickname") || "",
    peer: null,             // { name, status }
    connected: false,
    messages: [],           // { id, kind, who, me, ts, ... }
    transfers: new Map(),   // xferId -> transfer
    syncEnabled: false,
    syncDir: "both",        // 双向同步，保留字段仅为兼容
    downloadDir: localStorage.getItem("bl.downloadDir") || "",
    listening: false,
    platform: "",
    actualDownloadDir: "",
    logPath: "",
    page: "chat",
    layoutSide: localStorage.getItem("bl.layoutSide") || "right",
    // 代理：mine=本机列表，peer=对端同步过来的列表
    proxy: {
      mine: [], peer: [], enabled: true, peerEnabled: false,
      listeners: [],
    },
    proxyEditing: null,      // 正在编辑的本机条目 {id,label,host,port,kind}
    proxyError: "",
  linkRate: Number(localStorage.getItem("bl.linkRate") || 0),          // 代理快照读取失败时的提示
  };

  const sendQueue = [];     // 待发送（未连接时暂存）
  let escCount = 0;
  let escTimer = null;

  // ============ 后端桥接 ============
  async function invoke(cmd, args = {}) {
    if (IS_TAURI) {
      try {
        return await TAURI.core.invoke(cmd, args);
      } catch (e) {
        toast(String(e && e.message ? e.message : e), "err");
        throw e;
      }
    }
    return mockInvoke(cmd, args);
  }

  // 浏览器预览用的假后端
  const mockDevices = [
    { address: "A4:83:E7:12:9F:0C", name: "Zhang-Surface", paired: true },
    { address: "9C:F4:8E:5A:21:73", name: "Li-MacBook-Pro", paired: true },
    { address: "3C:2E:F5:88:07:B1", name: "Unknown Device", paired: false },
  ];

  // 预览模式的代理数据
  const mockProxyData = {
    mine: [
      { id: "local-http", label: "本机 HTTP 代理", host: "127.0.0.1", port: 7890, kind: "http" },
      { id: "office", label: "公司 SOCKS5", host: "10.0.0.8", port: 1080, kind: "socks5" },
    ],
    peer: [
      { id: "peer-1", label: "对方的 Clash", host: "127.0.0.1", port: 7891, kind: "http" },
    ],
    enabled: true, peerEnabled: true,
    listeners: [
      { id: "l-18080", port: 18080, mode: "direct", target: null, label: "", enabled: true, state: "监听中 · 127.0.0.1:18080" },
      { id: "l-18081", port: 18081, mode: "proxy", target: "peer-1", label: "走对方的 Clash", enabled: true, state: "监听中 · 127.0.0.1:18081" },
    ],
  };
  function mockProxy() {
    return {
      ...mockProxyData,
      mine: [...mockProxyData.mine],
      peer: [...mockProxyData.peer],
      listeners: mockProxyData.listeners.map((l) => ({ ...l })),
    };
  }

  async function mockInvoke(cmd, args) {
    switch (cmd) {
      case "app_info":
        return {
          name: "BlueLink", version: "0.1.0", platform: "preview", protocol_version: 1,
          downloadDir: "(应用目录)/BlueLink/downloads",
          logPath: "(应用目录)/BlueLink/logs/bluelink.log",
        };
      case "discover_devices":
        await sleep(700);
        return mockDevices;
      case "connect_peer":
        await sleep(500);
        return { ok: true };
      case "listen_peer":
        await sleep(400);
        return { ok: true };
      case "send_text":
        return { ok: true };
      case "file_offer":
        return { xferId: "x-" + Date.now() };
      case "file_chunk":
        return { ok: true };
      case "file_finish":
        return { ok: true };
      case "set_input_sync":
        return { ok: true };
      case "save_settings":
        return { ok: true };
      case "proxy_status":
        return mockProxy();
      case "proxy_save": {
        const e = args.entry || {};
        const list = mockProxyData.mine;
        const id = e.id || "p-" + Date.now();
        const entry = { id, label: e.label || `${e.host}:${e.port}`, host: e.host, port: e.port, kind: e.kind };
        const i = list.findIndex((x) => x.id === id);
        if (i >= 0) list[i] = entry; else list.push(entry);
        if (!mockProxyData.selected) mockProxyData.selected = id;
        return mockProxy();
      }
      case "proxy_delete":
        mockProxyData.mine = mockProxyData.mine.filter((x) => x.id !== args.id);
        if (mockProxyData.selected === args.id) mockProxyData.selected = mockProxyData.mine[0]?.id || null;
        return mockProxy();
      case "proxy_set_enabled":
        mockProxyData.enabled = !!args.enabled;
        return mockProxy();
      case "proxy_save_listener": {
        const l = args.listener || {};
        const port = l.port;
        if (mockProxyData.listeners.some((x) => x.port === port)) {
          throw `端口 ${port} 已经被另一个入口占用`;
        }
        mockProxyData.listeners.push({
          id: "l-" + port, port, mode: l.mode || "direct", target: l.target || null,
          label: l.label || "", enabled: true, state: `监听中 · 127.0.0.1:${port}`,
        });
        return mockProxy();
      }
      case "proxy_delete_listener":
        mockProxyData.listeners = mockProxyData.listeners.filter((x) => x.id !== args.id);
        return mockProxy();
      case "proxy_set_listener_enabled": {
        const l = mockProxyData.listeners.find((x) => x.id === args.id);
        if (l) {
          l.enabled = !!args.enabled;
          l.state = l.enabled ? `监听中 · 127.0.0.1:${l.port}` : "已停止";
        }
        return mockProxy();
      }
      default:
        return { ok: true };
    }
  }

  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  // ============ 工具 ============
  function toast(text, kind) {
    const el = document.createElement("div");
    el.className = "toast" + (kind ? " " + kind : "");
    el.textContent = text;
    $("toasts").appendChild(el);
    setTimeout(() => {
      el.style.transition = "opacity .25s, transform .25s";
      el.style.opacity = "0";
      el.style.transform = "translateY(6px)";
      setTimeout(() => el.remove(), 260);
    }, 2200);
  }

  function fmtSize(n) {
    if (n < 1024) return n + " B";
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + " KB";
    if (n < 1024 * 1024 * 1024) return (n / 1024 / 1024).toFixed(1) + " MB";
    return (n / 1024 / 1024 / 1024).toFixed(2) + " GB";
  }

  function fmtSpeed(bps) {
    if (!bps || bps < 1) return "—";
    return fmtSize(bps) + "/s";
  }

  function fmtEta(sec) {
    if (!isFinite(sec) || sec <= 0) return "—";
    const m = Math.floor(sec / 60);
    const s = Math.round(sec % 60);
    return m > 0 ? `${m} 分 ${s} 秒` : `${s} 秒`;
  }

  function fmtDay(ts) {
    const d = new Date(ts);
    const n = new Date();
    const same = (a, b) =>
      a.getFullYear() === b.getFullYear() &&
      a.getMonth() === b.getMonth() &&
      a.getDate() === b.getDate();
    if (same(d, n)) return "今天";
    const y = new Date(n);
    y.setDate(n.getDate() - 1);
    if (same(d, y)) return "昨天";
    if (d.getFullYear() !== n.getFullYear()) {
      return `${d.getFullYear()} 年 ${d.getMonth() + 1} 月 ${d.getDate()} 日`;
    }
    return `${d.getMonth() + 1} 月 ${d.getDate()} 日`;
  }

  function dayKey(ts) {
    const d = new Date(ts);
    return `${d.getFullYear()}-${d.getMonth()}-${d.getDate()}`;
  }

  function now() { return Date.now(); }

  function initial(name) {
    const s = String(name || "?").trim();
    return s ? s.slice(0, 1).toUpperCase() : "?";
  }

  // 本地文件路径 -> WebView 可加载的 asset URL（Tauri 2）
  function fileSrc(path) {
    if (!path) return "";
    try {
      if (IS_TAURI && TAURI.core && TAURI.core.convertFileSrc) {
        return TAURI.core.convertFileSrc(path);
      }
    } catch (e) { /* ignore */ }
    return "";
  }

  function fileIcon(name, mime) {
    const ext = (name.split(".").pop() || "").toLowerCase();
    if ((mime || "").startsWith("image/")) return "🖼";
    if ((mime || "").startsWith("video/")) return "🎬";
    if ((mime || "").startsWith("audio/")) return "🎵";
    if (["pdf"].includes(ext)) return "📕";
    if (["zip", "rar", "7z", "tar", "gz"].includes(ext)) return "🗜";
    if (["doc", "docx", "pages"].includes(ext)) return "📄";
    if (["xls", "xlsx", "csv", "numbers"].includes(ext)) return "📊";
    if (["ppt", "pptx", "key"].includes(ext)) return "📽";
    if (["exe", "msi", "dmg", "pkg", "app"].includes(ext)) return "📦";
    return "📄";
  }

  async function sha256Hex(arrayBuffer) {
    if (!crypto || !crypto.subtle) return "";
    const digest = await crypto.subtle.digest("SHA-256", arrayBuffer);
    return Array.from(new Uint8Array(digest))
      .map((b) => b.toString(16).padStart(2, "0"))
      .join("");
  }

  // ============ 视图切换 ============
  function showConnect() {
    $("viewConnect").classList.remove("hidden");
    $("viewChat").classList.add("hidden");
    $("nicknameInput").value = state.nickname;
  }

  function setPage(page) {
    state.page = page;
    [...document.querySelectorAll(".rail-item")].forEach((b) => {
      b.classList.toggle("active", b.dataset.page === page);
    });
    [...document.querySelectorAll(".page")].forEach((el) => {
      el.classList.toggle("hidden", el.dataset.page !== page);
    });
    if (page === "chat") scrollFeed();
    // 每次进代理页都重新拉一次：启动时若因时序没拿到，这里能补上；
    // 端口监听状态也可能在后台变了。
    if (page === "proxy") refreshProxy();
  }

  async function refreshProxy() {
    try {
      applyProxySnapshot(await invoke("proxy_status"));
      state.proxyError = "";
      renderProxy();
    } catch (e) {
      state.proxyError = errText(e);
      renderProxy();
    }
  }

  function showChat() {
    setPage("chat");
    $("viewConnect").classList.add("hidden");
    $("viewChat").classList.remove("hidden");
    renderAll();
  }

  // ============ 连接视图 ============
  async function scan() {
    const list = $("deviceList");
    $("scanSpinner").classList.remove("hidden");
    $("devicePanelTitle").textContent = "扫描中…";
    list.innerHTML = "";

    let devices = [];
    try {
      devices = await invoke("discover_devices");
    } catch (e) {
      // 已 toast
    }

    $("scanSpinner").classList.add("hidden");
    $("devicePanelTitle").textContent = "附近设备";

    if (!devices || !devices.length) {
      list.innerHTML = '<div class="empty">未发现设备。请确认蓝牙已开启，并在系统设置中完成配对。</div>';
      return;
    }

    list.innerHTML = "";
    for (const d of devices) {
      const row = document.createElement("div");
      row.className = "device-item";

      const av = document.createElement("div");
      av.className = "avatar";
      av.textContent = initial(d.name);
      // paired 缺省（旧后端）视为可连接，只有明确 false 才禁用
      const unpaired = d.paired === false;
      av.style.background = unpaired
        ? "#9aa4b5"
        : "linear-gradient(135deg,#7aa2ff,#4d7dff)";

      const meta = document.createElement("div");
      meta.className = "meta";
      const nm = document.createElement("div");
      nm.className = "name";
      nm.textContent = d.name || "(未命名设备)";
      const ad = document.createElement("div");
      ad.className = "addr";
      ad.textContent = d.address + (unpaired ? " · 未配对" : d.paired ? " · 已配对" : "");
      meta.append(nm, ad);

      const btn = document.createElement("button");
      btn.className = "btn primary";
      btn.textContent = "连接";
      btn.disabled = unpaired;
      if (unpaired) btn.title = "请先在系统蓝牙设置中配对";
      btn.addEventListener("click", () => connectTo(d));

      row.append(av, meta, btn);
      list.appendChild(row);
    }
  }

  async function connectTo(device) {
    const nick = $("nicknameInput").value.trim();
    if (!nick) {
      toast("请先填写昵称", "err");
      $("nicknameInput").focus();
      return;
    }
    setNickname(nick);

    $("connectTip").textContent = "正在连接 " + device.name + "…";
    try {
      const res = await invoke("connect_peer", { address: device.address, nickname: nick });
      const peerName = (res && res.peer && res.peer.name) || device.name || device.address;
      onConnected(peerName);
    } catch (e) {
      $("connectTip").textContent = "连接失败：" + (e && e.message ? e.message : e);
    }
  }

  async function listen() {
    const nick = $("nicknameInput").value.trim();
    if (!nick) {
      toast("请先填写昵称", "err");
      $("nicknameInput").focus();
      return;
    }
    setNickname(nick);
    try {
      await invoke("listen_peer", { nickname: nick });
      state.listening = true;
      $("devicePanelTitle").textContent = "等待对方连接…";
      $("scanSpinner").classList.remove("hidden");
      $("connectTip").textContent = "已进入监听状态，请让对方在 BlueLink 中扫描并连接本机。";
    } catch (e) {
      $("connectTip").textContent = "监听失败：" + (e && e.message ? e.message : e);
    }
  }

  function onConnected(peerName) {
    state.connected = true;
    state.peer = { name: peerName || "对端设备" };
    state.listening = false;
    const lb = $("linkBudget");
    if (lb) lb.textContent = "链路检测中…";
    $("scanSpinner").classList.add("hidden");
    showChat();
    sysNote("已与 " + state.peer.name + " 建立蓝牙连接");
    // 把本机记着的限速档位推给后端（同时会广播给对端）。
    invoke("set_link_rate", { rate: state.linkRate || 0 }).catch(() => {});
    flushQueue();
    toast("已连接", "ok");
    // 连接建立后默认就把输入同步打开：这是用户明确要求的行为。
    // 权限不足时 set_input_sync 会抛错，这里如实提示并把开关留在关闭状态。
    autoEnableSync();
  }

  async function autoEnableSync() {
    state.syncEnabled = false;
    renderSync();
    if (!IS_TAURI) {
      state.syncEnabled = true;
      renderSync();
      return;
    }
    try {
      await invoke("set_input_sync", {
        enabled: true, direction: "both", side: state.layoutSide,
      });
      state.syncEnabled = true;
      renderSync();
      toast("输入同步已自动开启", "ok");
    } catch (e) {
      state.syncEnabled = false;
      renderSync();
      toast("输入同步未开启：" + (e && e.message ? e.message : e), "err");
    }
  }

  function setNickname(v) {
    state.nickname = v;
    localStorage.setItem("bl.nickname", v);
    $("setNickname").value = v;
  }

  // ============ 渲染 ============
  function renderAll() {
    renderPeer();
    renderFeed();
    renderTransfers();
    renderSync();
    renderProxy();
    $("setNickname").value = state.nickname;
    $("setDownloadDir").value = state.downloadDir || state.actualDownloadDir || "";
    if (state.logPath) $("logPath").value = state.logPath;
    $("selfNick").textContent = state.nickname || "未设置";
    $("selfPlatform").textContent = state.platform || "—";
  }

  function renderPeer() {
    const name = state.peer ? state.peer.name : "未连接";
    $("peerName").textContent = name;
    $("topPeerName").textContent = name;
    $("peerAvatar").textContent = initial(name);
    const st = $("peerStatus");
    st.textContent = state.connected ? "已连接 · 蓝牙" : "未连接";
    st.className = "peer-status" + (state.connected ? " on" : "");
    $("liveDot").classList.toggle("on", state.connected);
  }

  function renderFeed() {
    const feed = $("feed");
    feed.innerHTML = "";
    if (!state.messages.length) {
      const e = document.createElement("div");
      e.className = "empty";
      e.textContent = "还没有消息，打个招呼吧";
      feed.appendChild(e);
      return;
    }
    let lastDay = "";
    for (const m of state.messages) {
      const day = dayKey(m.ts);
      if (day !== lastDay) {
        lastDay = day;
        const sep = document.createElement("div");
        sep.className = "day-sep";
        sep.dataset.day = day;
        sep.textContent = fmtDay(m.ts);
        feed.appendChild(sep);
      }
      feed.appendChild(renderMessage(m));
    }
    scrollFeed();
  }

  function renderMessage(m) {
    if (m.kind === "sys") {
      const n = document.createElement("div");
      n.className = "sys-note";
      n.textContent = m.body;
      return n;
    }

    const wrap = document.createElement("div");
    wrap.className = "msg" + (m.me ? " me" : "");

    const av = document.createElement("div");
    av.className = "avatar";
    av.textContent = initial(m.who);
    if (m.me) av.style.background = "linear-gradient(135deg,#8fb4ff,#2f6bff)";

    const body = document.createElement("div");
    body.className = "msg-body";

    if (!m.me) {
      const who = document.createElement("div");
      who.className = "msg-who";
      who.textContent = m.who;
      body.appendChild(who);
    }

    if (m.kind === "text") {
      body.appendChild(bubble(m.body));
    } else if (m.kind === "media") {
      body.appendChild(bubble(mediaNode(m), true));
    } else if (m.kind === "file") {
      body.appendChild(bubble(fileNode(m), false));
    }

    wrap.append(av, body);
    return wrap;
  }

  function bubble(child, isMedia) {
    const b = document.createElement("div");
    b.className = "bubble";
    if (typeof child === "string") {
      b.textContent = child;
    } else {
      if (isMedia) b.classList.add("media");
      b.appendChild(child);
    }
    return b;
  }

  function mediaNode(m) {
    const frag = document.createElement("div");
    frag.className = "media";
    const src = m.url || fileSrc(m.path);
    let el;
    if (m.mime && m.mime.startsWith("video/")) {
      el = document.createElement("video");
      el.src = src;
      el.controls = true;
      el.preload = "metadata";
    } else {
      el = document.createElement("img");
      el.src = src;
      el.alt = m.name || "图片";
      el.loading = "lazy";
    }
    el.addEventListener("error", () => {
      // 文件还在对方机器上或路径不可读时，给一个可点击的占位而非裂图
      const ph = document.createElement("div");
      ph.className = "media-broken";
      ph.textContent = "图片未就绪 · " + (m.name || "文件");
      frag.replaceChild(ph, el);
    }, { once: true });
    frag.appendChild(el);
    el.addEventListener("load", scrollFeed);
    el.addEventListener("loadedmetadata", scrollFeed);
    if (m.name) {
      const cap = document.createElement("div");
      cap.className = "cap";
      cap.textContent = m.name + (m.size ? " · " + fmtSize(m.size) : "");
      frag.appendChild(cap);
    }
    return frag;
  }

  function fileNode(m) {
    const box = document.createElement("div");
    box.className = "file-msg";
    if (m.xferId) box.dataset.xfer = m.xferId;

    const ico = document.createElement("div");
    ico.className = "file-ico";
    ico.textContent = fileIcon(m.name || "", m.mime);

    const info = document.createElement("div");
    info.className = "file-info";
    const nm = document.createElement("div");
    nm.className = "file-name";
    nm.textContent = m.name || "文件";
    const mt = document.createElement("div");
    mt.className = "file-meta";
    mt.textContent = [fmtSize(m.size || 0), m.status || ""].filter(Boolean).join(" · ");
    info.append(nm, mt);

    box.append(ico, info);

    if (m.status === "完成" && m.url) {
      const btn = document.createElement("button");
      btn.className = "file-open";
      btn.textContent = "打开";
      btn.addEventListener("click", () => openFile(m));
      box.appendChild(btn);
    }
    return box;
  }

  // 只更新已有卡片的状态与「打开」按钮，不重建整个消息流：
  // 重建会把用户正在看的历史滚到底，图片也会重新解码闪一下。
  function refreshMessageStatus() {
    const feed = $("feed");
    for (const m of state.messages) {
      if (!m.xferId) continue;
      const box = feed.querySelector(`.file-msg[data-xfer="${m.xferId}"]`);
      if (!box) continue;
      const mt = box.querySelector(".file-meta");
      if (mt) {
        mt.textContent = [fmtSize(m.size || 0), m.status || ""]
          .filter(Boolean)
          .join(" · ");
      }
      if (m.status === "完成" && m.url && !box.querySelector(".file-open")) {
        const btn = document.createElement("button");
        btn.className = "file-open";
        btn.textContent = "打开";
        btn.addEventListener("click", () => openFile(m));
        box.appendChild(btn);
      }
    }
  }

  function openFile(m) {
    if (!m.url) return;
    if (IS_TAURI) {
      invoke("open_path", { path: m.path }).catch(() => {});
    } else {
      window.open(m.url, "_blank");
    }
  }

  function scrollFeed() {
    const feed = $("feed");
    feed.scrollTop = feed.scrollHeight;
  }

  function pushMessage(m) {
    m.ts = m.ts || now();
    state.messages.push(m);
    const feed = $("feed");
    if (feed.querySelector(".empty")) feed.innerHTML = "";
    if (m.kind !== "sys") {
      const day = dayKey(m.ts);
      const lastSep = [...feed.querySelectorAll(".day-sep")].pop();
      if (!lastSep || lastSep.dataset.day !== day) {
        const sep = document.createElement("div");
        sep.className = "day-sep";
        sep.dataset.day = day;
        sep.textContent = fmtDay(m.ts);
        feed.appendChild(sep);
      }
    }
    feed.appendChild(renderMessage(m));
    scrollFeed();
  }

  function sysNote(text) {
    pushMessage({ kind: "sys", body: text });
  }

  // ============ 传输队列 ============
  function statusText(t) {
    if (t.status === "传输中") {
      if (t.remotePaused) return "对方已暂停";
      return t.paused ? "已暂停" : "传输中";
    }
    return t.status;
  }

  function actionBtn(id, act, label, kind) {
    const b = document.createElement("button");
    b.className = "btn ghost" + (kind === "danger" ? " danger" : "");
    b.dataset.act = act;
    b.dataset.id = id;
    b.textContent = label;
    return b;
  }

  // 传输中的进度事件每秒能来好几次，整列表重建会把按钮从 DOM 里换掉，
  // 按下与松开之间目标一变，click 就不触发了（表现为「点了没反应」）。
  // 这里把它节流到 10 Hz，配合 pointerdown 触发，基本不会再丢点击。
  let renderTimer = null;
  let renderAt = 0;
  function renderTransfers() {
    const now = Date.now();
    if (now - renderAt >= 100) {
      renderAt = now;
      renderTransfersNow();
      return;
    }
    if (renderTimer) return;
    renderTimer = setTimeout(() => {
      renderTimer = null;
      renderAt = Date.now();
      renderTransfersNow();
    }, 100);
  }

  function renderTransfersNow() {
    const items = [...state.transfers.values()];
    const list = $("xferListPage");
    $("railCount").textContent = String(items.length);

    if (!items.length) {
      list.innerHTML = '<div class="empty">暂无传输任务</div>';
      return;
    }

    list.innerHTML = "";
    for (const t of items) {
      const box = document.createElement("div");
      box.className = "xfer-item full";

      const top = document.createElement("div");
      top.className = "xfer-top";
      const nm = document.createElement("span");
      nm.className = "xfer-name";
      nm.textContent = (t.dir === "out" ? "发送 · " : "接收 · ") + t.name;
      const pct = document.createElement("span");
      pct.className = "xfer-pct";
      pct.textContent = t.status === "完成" ? "100%"
        : t.status === "传输中" ? Math.floor(t.progress * 100) + "%"
        : t.status;
      top.append(nm, pct);

      const sub = document.createElement("div");
      sub.className = "xfer-sub";
      const left = document.createElement("span");
      left.textContent = t.status === "传输中"
        ? (t.remotePaused ? "对方已暂停"
          : t.paused ? "已暂停"
          : fmtSpeed(t.speed) + " · 剩余 " + fmtEta(t.eta))
        : statusText(t);
      const right = document.createElement("span");
      right.textContent = fmtSize(t.done) + " / " + fmtSize(t.size);
      sub.append(left, right);

      const bar = document.createElement("div");
      bar.className = "bar";
      const fill = document.createElement("i");
      fill.style.width = Math.max(0, Math.min(100, Math.floor(t.progress * 100))) + "%";
      if (t.status === "完成") fill.className = "done";
      if (t.status === "失败" || t.status === "已取消") fill.className = "fail";
      bar.appendChild(fill);

      const actions = document.createElement("div");
      actions.className = "xfer-actions";
      if (t.status === "传输中") {
        // 只有发送端能真正控制节奏：接收端的暂停/取消发不出有效的反向控制，
        // 留着按钮只会让用户以为点了就能停，实际数据照收。
        if (t.dir === "out") {
          actions.appendChild(actionBtn(t.id, "pause", t.paused ? "继续" : "暂停"));
          actions.appendChild(actionBtn(t.id, "cancel", "取消", "danger"));
        }
      } else {
        actions.appendChild(actionBtn(t.id, "remove", "删除"));
      }

      if (actions.childElementCount) box.append(top, sub, bar, actions);
      else box.append(top, sub, bar);
      list.appendChild(box);
    }
  }

  function deleteTransfer(id) {
    state.transfers.delete(id);
    renderTransfers();
  }

  async function cancelTransfer(id) {
    const t = state.transfers.get(id);
    if (!t) return;
    t.status = "已取消";
    t.cancelled = true;
    t.paused = false;
    t.remotePaused = false;
    renderTransfers();
    try { await invoke("cancel_transfer", { xferId: id }); } catch (e) { /* ignore */ }
  }

  async function togglePause(id) {
    const t = state.transfers.get(id);
    if (!t) return;
    t.paused = !t.paused;
    t.remotePaused = false;
    renderTransfers();
    // 把暂停状态告诉对端，避免对端继续推块
    try {
      await invoke("pause_transfer", { xferId: id, paused: t.paused });
    } catch (e) {
      toast("暂停状态同步失败：" + (e && e.message ? e.message : e), "err");
    }
  }

  function clearDone() {
    for (const [id, t] of [...state.transfers]) {
      if (t.status !== "传输中") state.transfers.delete(id);
    }
    renderTransfers();
  }

  function upsertTransfer(t) {
    state.transfers.set(t.id, t);
    renderTransfers();
  }

  // ============ 输入同步 ============
  const SIDE_NAME = { left: "左侧", right: "右侧", top: "上方", bottom: "下方" };

  // ============ 代理 ============
  function esc(v) {
    return String(v == null ? "" : v)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }
  const KIND_NAME = { http: "HTTP", https: "HTTPS", socks4: "SOCKS4", socks5: "SOCKS5" };

  function applyProxySnapshot(snap) {
    if (!snap) return;
    state.proxy = {
      mine: snap.mine || [],
      peer: snap.peer || [],
      enabled: !!snap.enabled,
      peerEnabled: !!snap.peerEnabled,
      listeners: snap.listeners || [],
    };
  }

  function errText(e) {
    return typeof e === "string" ? e : (e && e.message) || String(e);
  }

  function peerLabelOf(id) {
    const e = state.proxy.peer.find((x) => x.id === id);
    return e ? (e.label || `${e.host}:${e.port}`) : (id || "未指定");
  }

  function modeText(l) {
    return l.mode === "proxy"
      ? `经对方代理 · ${peerLabelOf(l.target)}`
      : "经对方直连出网";
  }

  function listenerHtml(l) {
    const live = /监听中/.test(l.state || "");
    const bad = /占用|失败|中断/.test(l.state || "");
    const cls = live ? "on" : bad ? "bad" : "";
    return `<div class="proxy-item${l.enabled ? "" : " dim"}">
      <div class="proxy-main">
        <div class="proxy-label">127.0.0.1:${l.port}${l.label ? ` · ${esc(l.label)}` : ""}</div>
        <div class="proxy-addr">${esc(modeText(l))}</div>
      </div>
      <span class="lstate ${cls}">${esc(l.state || "未启动")}</span>
      <span class="proxy-ops">
        <button class="icon-btn" data-lact="toggle" data-id="${esc(l.id)}">${l.enabled ? "停用" : "启用"}</button>
        <button class="icon-btn danger" data-lact="del" data-id="${esc(l.id)}">删除</button>
      </span>
    </div>`;
  }

  function proxyItemHtml(e, editable) {
    const kind = KIND_NAME[e.kind] || (e.kind || "").toUpperCase();
    const socks = /^socks/i.test(e.kind || "");
    const ops = editable
      ? `<span class="proxy-ops">
           <button class="icon-btn" data-act="edit" data-id="${esc(e.id)}">编辑</button>
           <button class="icon-btn danger" data-act="del" data-id="${esc(e.id)}">删除</button>
         </span>`
      : "";
    return `<div class="proxy-item">
      <div class="proxy-main">
        <div class="proxy-label">${esc(e.label || "未命名代理")}</div>
        <div class="proxy-addr">${esc(e.host)}:${e.port}</div>
      </div>
      <span class="proxy-kind${socks ? " socks" : ""}">${esc(kind)}</span>
      ${ops}
    </div>`;
  }

  function renderProxy() {
    const p = state.proxy;

    // 入口端口
    const list = $("listenerList");
    list.innerHTML = (state.proxyError
      ? `<div class="empty">代理配置读取失败：${esc(state.proxyError)}</div>`
      : "") + (p.listeners.length
      ? p.listeners.map(listenerHtml).join("")
      : '<div class="empty">还没有入口端口</div>');
    const live = p.listeners.filter((l) => /监听中/.test(l.state || "")).length;
    $("proxyPortBadge").textContent = live ? `${live} 个端口监听中` : "未监听";
    $("proxyPortBadge").classList.toggle("on", live > 0);

    // 本机代理清单
    const mine = $("proxyMine");
    mine.innerHTML = p.mine.length
      ? p.mine.map((e) => proxyItemHtml(e, true)).join("")
      : '<div class="empty">还没有代理配置</div>';

    // 开关
    const sw = $("proxyEnabled");
    sw.classList.toggle("on", p.enabled);
    sw.setAttribute("aria-checked", p.enabled ? "true" : "false");

    // 对方代理清单
    const peer = $("proxyPeer");
    peer.innerHTML = p.peer.length
      ? p.peer.map((e) => proxyItemHtml(e, false)).join("")
      : '<div class="empty">' + (state.connected ? "对方还没有配置代理" : "未连接") + "</div>";
    $("proxyPeerHint").textContent = p.peer.length
      ? (p.peerEnabled ? "对方允许本机借用这些代理。" : "对方已关闭「本机代理」开关，借用会被拒绝。")
      : "对方还没有同步代理配置。";
  }

  // ---- 本机代理条目 ----

  function openProxyForm(entry) {
    state.proxyEditing = entry || { id: "", label: "", host: "127.0.0.1", port: 7890, kind: "http" };
    $("proxyFormTitle").textContent = entry ? "编辑代理" : "新增代理";
    $("pfLabel").value = state.proxyEditing.label || "";
    $("pfKind").value = state.proxyEditing.kind || "http";
    $("pfHost").value = state.proxyEditing.host || "";
    $("pfPort").value = state.proxyEditing.port || "";
    $("proxyForm").classList.remove("hidden");
    $("pfLabel").focus();
  }

  function closeProxyForm() {
    state.proxyEditing = null;
    $("proxyForm").classList.add("hidden");
  }

  async function saveProxy() {
    const e = state.proxyEditing || {};
    const host = $("pfHost").value.trim();
    const port = parseInt($("pfPort").value, 10);
    if (!host) return toast("请填写代理地址", "err");
    if (!port || port < 1 || port > 65535) return toast("端口要在 1–65535 之间", "err");
    const entry = {
      id: e.id || "",
      label: $("pfLabel").value.trim() || `${host}:${port}`,
      host,
      port,
      kind: $("pfKind").value,
    };
    try {
      applyProxySnapshot(await invoke("proxy_save", { entry }));
      closeProxyForm();
      renderProxy();
      toast("已保存代理");
    } catch (err) {
      toast("保存失败：" + errText(err), "err");
    }
  }

  async function deleteProxy(id) {
    const e = state.proxy.mine.find((x) => x.id === id);
    if (!e) return;
    if (!confirm(`删除代理「${e.label || e.host}」？`)) return;
    try {
      applyProxySnapshot(await invoke("proxy_delete", { id }));
      renderProxy();
      toast("已删除");
    } catch (_) {}
  }

  async function toggleProxyEnabled() {
    const next = !state.proxy.enabled;
    try {
      applyProxySnapshot(await invoke("proxy_set_enabled", { enabled: next }));
      renderProxy();
      toast(next ? "已允许对方借用本机代理" : "已关闭本机代理共享");
    } catch (_) {}
  }

  // ---- 入口端口 ----

  function nextFreePort() {
    const used = new Set(state.proxy.listeners.map((l) => l.port));
    let p = 18080;
    while (used.has(p)) p += 1;
    return p;
  }

  function syncListenerForm() {
    const mode = $("lfMode").value;
    $("lfTargetWrap").classList.toggle("hidden", mode !== "proxy");
    if (mode !== "proxy") return;
    const sel = $("lfTarget");
    const cur = sel.value;
    sel.innerHTML = state.proxy.peer.length
      ? state.proxy.peer.map((e) => `<option value="${esc(e.id)}">${esc(e.label || e.host)} · ${esc((KIND_NAME[e.kind] || e.kind || "").toUpperCase())} ${esc(e.host)}:${e.port}</option>`).join("")
      : '<option value="">对方还没有可用代理</option>';
    if (cur) sel.value = cur;
  }

  function openListenerForm() {
    $("listenerFormTitle").textContent = "新增入口端口";
    $("lfPort").value = nextFreePort();
    $("lfMode").value = "direct";
    $("lfLabel").value = "";
    syncListenerForm();
    $("listenerForm").classList.remove("hidden");
    $("lfPort").focus();
  }

  function closeListenerForm() {
    $("listenerForm").classList.add("hidden");
  }

  async function saveListener() {
    const port = parseInt($("lfPort").value, 10);
    if (!port || port < 1024 || port > 65535) return toast("端口要在 1024–65535 之间", "err");
    const mode = $("lfMode").value;
    const target = mode === "proxy" ? ($("lfTarget").value || null) : null;
    if (mode === "proxy" && !target) return toast("对方还没有可用代理", "err");
    const listener = {
      id: "",
      port,
      mode,
      target,
      label: $("lfLabel").value.trim(),
      enabled: true,
    };
    try {
      applyProxySnapshot(await invoke("proxy_save_listener", { listener }));
      closeListenerForm();
      renderProxy();
      toast(`已新增入口 127.0.0.1:${port}`);
    } catch (e) {
      toast("保存失败：" + errText(e), "err");
    }
  }

  async function deleteListener(id) {
    const l = state.proxy.listeners.find((x) => x.id === id);
    if (!l) return;
    if (!confirm(`删除入口 127.0.0.1:${l.port}？`)) return;
    try {
      applyProxySnapshot(await invoke("proxy_delete_listener", { id }));
      renderProxy();
      toast("已删除入口");
    } catch (e) {
      toast("删除失败：" + errText(e), "err");
    }
  }

  async function toggleListener(id) {
    const l = state.proxy.listeners.find((x) => x.id === id);
    if (!l) return;
    try {
      applyProxySnapshot(await invoke("proxy_set_listener_enabled", { id, enabled: !l.enabled }));
      renderProxy();
    } catch (e) {
      toast("操作失败：" + errText(e), "err");
    }
  }

  function renderSync() {
    const sw = $("syncSwitch");
    sw.classList.toggle("on", state.syncEnabled);
    sw.setAttribute("aria-checked", state.syncEnabled ? "true" : "false");

    const badge = $("syncState");
    badge.textContent = state.syncEnabled ? "已启用" : "未启用";
    badge.classList.toggle("on", state.syncEnabled);

    [...$("layoutPicker").children].forEach((c) => {
      if (!c.dataset.side) return;
      c.classList.toggle("sel", c.dataset.side === state.layoutSide);
    });
    $("layoutHint").textContent = "当前：对方在本机" + (SIDE_NAME[state.layoutSide] || "右侧");

    const hint = $("syncHint");
    hint.classList.toggle("hidden", !state.syncEnabled);
    if (state.syncEnabled) {
      hint.textContent = "双向同步已开启：把鼠标推向屏幕"
        + (SIDE_NAME[state.layoutSide] || "右侧")
        + "边缘即可接管对方，鼠标滑回本机边缘就收回来；Esc 三次紧急停止。";
    }
  }

  async function toggleSync() {
    const next = !state.syncEnabled;
    if (next && !state.connected) {
      toast("请先连接设备", "err");
      return;
    }
    try {
      await invoke("set_input_sync", {
        enabled: next, direction: "both", side: state.layoutSide,
      });
      state.syncEnabled = next;
      renderSync();
      toast(next ? "输入同步已开启" : "输入同步已关闭", next ? "ok" : "");
      if (next && !IS_TAURI) {
        toast("预览模式下不会真正控制鼠标键盘");
      }
    } catch (e) {
      toast("切换失败：" + (e && e.message ? e.message : e), "err");
    }
  }

  function emergencyStop() {
    if (!state.syncEnabled) return;
    state.syncEnabled = false;
    invoke("set_input_sync", { enabled: false, direction: "both", side: state.layoutSide }).catch(() => {});
    renderSync();
    toast("输入同步已紧急停止", "err");
  }

  // ============ 发送文本 ============
  async function sendText() {
    const input = $("msgInput");
    const body = input.value.trim();
    if (!body) return;

    input.value = "";
    autoGrow(input);
    updateSendState();

    const id = "m-" + now() + "-" + Math.random().toString(36).slice(2, 8);
    pushMessage({ id, kind: "text", who: state.nickname || "我", me: true, body });

    if (!state.connected) {
      sendQueue.push({ type: "text", body });
      return;
    }
    try {
      await invoke("send_text", { body });
    } catch (e) {
      toast("发送失败，已加入待发队列", "err");
      sendQueue.push({ type: "text", body });
    }
  }

  async function flushQueue() {
    if (!sendQueue.length) return;
    const q = sendQueue.splice(0, sendQueue.length);
    for (const item of q) {
      if (item.type === "text") {
        invoke("send_text", { body: item.body }).catch(() => sendQueue.push(item));
      }
    }
  }

  function updateSendState() {
    const v = $("msgInput").value.trim();
    $("btnSend").disabled = !v;
    $("charCount").textContent = v.length ? v.length + " 字" : "";
  }

  function autoGrow(el) {
    el.style.height = "auto";
    el.style.height = Math.min(el.scrollHeight, 140) + "px";
  }

  // ============ 发送文件 ============
  function stampName() {
    const d = new Date();
    const p = (n) => String(n).padStart(2, "0");
    return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}`;
  }

  async function sendFiles(files) {
    if (!files || !files.length) return;
    if (!state.connected) {
      toast("请先连接设备", "err");
      return;
    }
    // 先把所有文件的 offer 都发出去，让对方立刻看到排队中的任务；
    // 再逐个灌数据。否则第二个文件要等第一个传完才在对端出现。
    const jobs = [];
    for (const file of files) {
      const job = await prepareFile(file);
      if (job) jobs.push(job);
    }
    for (const job of jobs) {
      await pumpFile(job);
    }
  }

  // 第一步：协商（建本地条目 + 发 offer），此时还没开始传数据
  async function prepareFile(file) {
    const isMedia = file.type.startsWith("image/") || file.type.startsWith("video/");
    const mime = file.type || "application/octet-stream";

    const localUrl = URL.createObjectURL(file);
    const msg = {
      kind: isMedia ? "media" : "file",
      who: state.nickname || "我",
      me: true,
      name: file.name,
      size: file.size,
      mime,
      url: localUrl,
      status: "等待中",
    };
    pushMessage(msg);

    const localId = "x-" + now() + "-" + Math.random().toString(36).slice(2, 8);
    const t = {
      id: localId, name: file.name, size: file.size,
      done: 0, progress: 0, speed: 0, eta: 0,
      status: "等待中", dir: "out", startedAt: now(),
    };
    upsertTransfer(t);

    try {
      const hash =
        file.size <= 32 * 1024 * 1024
          ? await sha256Hex(await file.arrayBuffer())
          : "";
      const offer = await invoke("file_offer", {
        name: file.name, size: file.size, mime, sha256: hash,
      });
      const realId = (offer && offer.xferId) || localId;
      if (realId !== localId) {
        state.transfers.delete(localId);
        t.id = realId;
        state.transfers.set(realId, t);
        renderTransfers();
      }
      msg.xferId = realId;
      return { file, msg, t, realId };
    } catch (e) {
      t.status = "失败";
      msg.status = "失败";
      upsertTransfer(t);
      toast("发送失败：" + (e && e.message ? e.message : e), "err");
      return null;
    }
  }

  // 第二步：灌数据
  async function pumpFile(job) {
    const { file, msg, t, realId } = job;
    const stopped = () => t.cancelled || t.status === "已取消";
    if (stopped()) return;
    t.status = "传输中";
    msg.status = "传输中";
    upsertTransfer(t);

    try {
      const total = Math.ceil(file.size / CHUNK_SIZE);
      let sent = 0;
      const t0 = now();

      for (let i = 0; i < total; i++) {
        if (stopped()) break;
        while ((t.paused || t.remotePaused) && !stopped()) await sleep(120);
        if (stopped()) break;

        const start = i * CHUNK_SIZE;
        const end = Math.min(start + CHUNK_SIZE, file.size);
        const chunk = new Uint8Array(await file.slice(start, end).arrayBuffer());
        await invoke("file_chunk", {
          xferId: realId,
          index: i,
          offset: start,
          data: Array.from(chunk),
        });
        sent = end;
        if (stopped()) break;
        const elapsed = (now() - t0) / 1000 || 1;
        t.done = sent;
        t.progress = sent / file.size;
        t.speed = sent / elapsed;
        t.eta = (file.size - sent) / (t.speed || 1);
        upsertTransfer(t);
      }

      if (stopped()) {
        msg.status = "已取消";
        refreshMessageStatus();
        return;
      }

      await invoke("file_finish", { xferId: realId });
      t.status = "完成";
      t.progress = 1;
      upsertTransfer(t);
      msg.status = "完成";
      refreshMessageStatus();
      toast("已发送 " + file.name, "ok");
    } catch (e) {
      if (t.status === "已取消") {
        msg.status = "已取消";
      } else {
        t.status = "失败";
        msg.status = "失败";
        toast("发送失败：" + (e && e.message ? e.message : e), "err");
      }
      upsertTransfer(t);
      // 本机发送出错不该顺手把对端的任务也取消掉：以前这里回发
      // cancel_transfer，对端再回一帧取消，两端会互相放大。
      refreshMessageStatus();
    }
  }


  async function pickDownloadDir() {
    if (!IS_TAURI) {
      toast("预览模式下无法选择目录");
      return;
    }
    try {
      const dir = await invoke("pick_download_dir");
      if (dir) {
        state.downloadDir = dir;
        localStorage.setItem("bl.downloadDir", dir);
        $("setDownloadDir").value = dir;
        toast("保存目录已更新", "ok");
      }
    } catch (e) {
      toast("选择目录失败", "err");
    }
  }

  async function openLog() {
    if (!IS_TAURI) {
      toast("预览模式下没有运行日志");
      return;
    }
    try {
      const path = await invoke("log_path");
      $("logPath").value = path;
      await invoke("open_path", { path });
    } catch (e) {
      toast("打开日志失败：" + (e && e.message ? e.message : e), "err");
    }
  }

  // ============ 事件绑定 ============
  function bind() {
    $("btnScan").addEventListener("click", scan);
    $("btnListen").addEventListener("click", listen);
    $("nicknameInput").addEventListener("keydown", (e) => {
      if (e.key === "Enter") scan();
    });

    $("btnSend").addEventListener("click", sendText);
    $("msgInput").addEventListener("input", () => {
      autoGrow($("msgInput"));
      updateSendState();
    });
    $("msgInput").addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
        e.preventDefault();
        sendText();
      }
    });

    $("btnPickFile").addEventListener("click", () => $("filePicker").click());
    $("btnPickImage").addEventListener("click", () => $("imagePicker").click());
    $("filePicker").addEventListener("change", (e) => {
      sendFiles([...e.target.files]);
      e.target.value = "";
    });
    $("imagePicker").addEventListener("change", (e) => {
      sendFiles([...e.target.files]);
      e.target.value = "";
    });

    document.querySelector(".rail-nav").addEventListener("click", (e) => {
      const item = e.target.closest(".rail-item");
      if (item) setPage(item.dataset.page);
    });

    $("xferListPage").addEventListener("pointerdown", (e) => {
      if (e.button !== 0) return;
      const btn = e.target.closest("[data-act]");
      if (!btn) return;
      const { act, id } = btn.dataset;
      if (act === "pause") togglePause(id);
      else if (act === "cancel") cancelTransfer(id);
      else if (act === "remove") deleteTransfer(id);
    });
    $("btnClearDone").addEventListener("click", clearDone);

  const rateMode = $("rateMode");
  if (rateMode) {
    rateMode.value = String(state.linkRate || 0);
    rateMode.addEventListener("change", async () => {
      const v = Number(rateMode.value) || 0;
      state.linkRate = v;
      localStorage.setItem("bl.linkRate", String(v));
      try {
        const r = await invoke("set_link_rate", { rate: v });
        if (r && r.others !== undefined) {
          $("linkBudget").textContent =
            r.rate > 0
              ? `限速 ${Math.round(r.rate / 1024)} KB/s`
              : "不限速";
        }
      } catch (e) {
        sysNote("设置限速失败：" + (e?.message || e));
      }
    });
  }

    // ---- 代理 ----
    $("btnAddProxy").addEventListener("click", () => openProxyForm(null));
    $("btnCancelProxy").addEventListener("click", closeProxyForm);
    $("btnSaveProxy").addEventListener("click", saveProxy);
    $("btnAddListener").addEventListener("click", openListenerForm);
    $("btnCancelListener").addEventListener("click", closeListenerForm);
    $("btnSaveListener").addEventListener("click", saveListener);
    $("lfMode").addEventListener("change", syncListenerForm);
    $("listenerList").addEventListener("click", (e) => {
      const b = e.target.closest("[data-lact]");
      if (!b) return;
      if (b.dataset.lact === "toggle") toggleListener(b.dataset.id);
      else if (b.dataset.lact === "del") deleteListener(b.dataset.id);
    });
    $("proxyEnabled").addEventListener("click", toggleProxyEnabled);
    $("proxyEnabled").addEventListener("keydown", (e) => {
      if (e.key === "Enter" || e.key === " ") { e.preventDefault(); toggleProxyEnabled(); }
    });
    $("proxyMine").addEventListener("click", (e) => {
      const b = e.target.closest("[data-act]");
      if (!b) return;
      const id = b.dataset.id;
      if (b.dataset.act === "edit") openProxyForm(state.proxy.mine.find((x) => x.id === id));
      else if (b.dataset.act === "del") deleteProxy(id);
    });

    $("layoutPicker").addEventListener("click", (e) => {
      const cell = e.target.closest(".lp-cell[data-side]");
      if (!cell) return;
      state.layoutSide = cell.dataset.side;
      localStorage.setItem("bl.layoutSide", state.layoutSide);
      renderSync();
      if (state.syncEnabled) {
        invoke("set_input_sync", {
          enabled: true, direction: "both", side: state.layoutSide,
        }).catch(() => {});
      }
    });

    $("btnPickDir").addEventListener("click", pickDownloadDir);
    $("btnOpenLog").addEventListener("click", openLog);
    $("setNickname").addEventListener("change", (e) => {
      setNickname(e.target.value.trim());
      invoke("save_settings", { nickname: state.nickname, downloadDir: state.downloadDir }).catch(() => {});
    });

    $("btnDisconnect").addEventListener("click", async () => {
      if (!state.connected) return;
      try { await invoke("disconnect"); } catch (e) { /* ignore */ }
      state.connected = false;
      state.peer = null;
      state.syncEnabled = false;
      try {
      applyProxySnapshot(await invoke("proxy_status"));
      renderProxy();
    } catch (_) { /* 预览模式忽略 */ }

    showConnect();
      toast("已断开连接");
    });

    $("btnClear").addEventListener("click", () => {
      state.messages = [];
      renderFeed();
    });

    $("syncSwitch").addEventListener("click", toggleSync);
    $("syncSwitch").addEventListener("keydown", (e) => {
      if (e.key === "Enter" || e.key === " ") { e.preventDefault(); toggleSync(); }
    });
    // 拖拽发送
    const feed = $("viewChat");
    let dragDepth = 0;
    feed.addEventListener("dragenter", (e) => {
      e.preventDefault();
      dragDepth++;
      $("dropHint").classList.remove("hidden");
    });
    feed.addEventListener("dragover", (e) => e.preventDefault());
    feed.addEventListener("dragleave", (e) => {
      e.preventDefault();
      if (--dragDepth <= 0) {
        dragDepth = 0;
        $("dropHint").classList.add("hidden");
      }
    });
    feed.addEventListener("drop", (e) => {
      e.preventDefault();
      dragDepth = 0;
      $("dropHint").classList.add("hidden");
      if (e.dataTransfer && e.dataTransfer.files.length) {
        sendFiles([...e.dataTransfer.files]);
      }
    });

    // 粘贴图片发送（Ctrl/Cmd+V）
    document.addEventListener("paste", async (e) => {
      if (!state.connected) return;
      const items = e.clipboardData && e.clipboardData.items;
      if (!items) return;
      const files = [];
      for (const it of items) {
        if (it.kind !== "file" || !/^image\//.test(it.type)) continue;
        const f = it.getAsFile();
        if (!f) continue;
        const ext = (f.type.split("/")[1] || "png").replace("jpeg", "jpg");
        files.push(
          new File([f], `粘贴图片-${stampName()}.${ext}`, { type: f.type })
        );
      }
      if (files.length) {
        e.preventDefault();
        sendFiles(files);
        return;
      }
      // WebView 拿不到剪贴板里的文件/位图时，让系统剪贴板直接给一份 PNG。
      try {
        const b64 = await invoke("read_clipboard_image");
        if (!b64) return;
        e.preventDefault();
        const bin = atob(b64);
        const arr = new Uint8Array(bin.length);
        for (let i = 0; i < bin.length; i++) arr[i] = bin.charCodeAt(i);
        sendFiles([
          new File([arr], `粘贴图片-${stampName()}.png`, { type: "image/png" }),
        ]);
      } catch (_) {}
    });

    // Esc 三次紧急停止
    document.addEventListener("keydown", (e) => {
      if (e.key !== "Escape") return;
      if (!state.syncEnabled) return;
      escCount++;
      clearTimeout(escTimer);
      escTimer = setTimeout(() => (escCount = 0), 1200);
      if (escCount >= 3) {
        escCount = 0;
        emergencyStop();
      }
    });
  }

  // ============ 后端事件 ============
  async function bindBackendEvents() {
    if (!IS_TAURI) return;
    const { listen } = TAURI.event;

    await listen("peer-connected", (ev) => {
      const p = ev.payload || {};
      onConnected(p.name || "对端设备");
    });

    await listen("peer-disconnected", () => {
      state.connected = false;
      state.syncEnabled = false;
      const lb2 = $("linkBudget");
      if (lb2) lb2.textContent = "未连接，暂不限速";
      state.peer = null;
      showConnect();
      sysNote("对方已断开连接");
      toast("对方已断开", "err");
    });

    await listen("message", (ev) => {
      const m = ev.payload || {};
      pushMessage({
        kind: "text",
        who: m.who || (state.peer ? state.peer.name : "对方"),
        me: false,
        body: m.body || "",
        ts: m.ts ? Number(m.ts) : now(),
      });
    });

    await listen("transfer-progress", (ev) => {
      const p = ev.payload || {};
      const t = state.transfers.get(p.xferId) || {
        id: p.xferId, name: p.name || "文件", size: p.size || 0,
        done: 0, progress: 0, speed: 0, eta: 0, status: "传输中",
        dir: p.dir || "in", startedAt: now(),
      };
      t.done = p.done || 0;
      t.size = p.size || t.size;
      t.progress = t.size ? t.done / t.size : 0;
      t.speed = p.speed || 0;
      t.eta = p.eta || 0;
      // 已取消 / 失败 / 完成是终态：迟到的进度事件不能把它改回「传输中」，
      // 否则发送循环会以为自己还该继续发（表现为「点了取消失败，还得先暂停」）。
      if (t.status === "传输中" || t.status === "等待中" || !t.status) {
        t.status = p.status || "传输中";
      }
      upsertTransfer(t);
    });

    await listen("transfer-done", (ev) => {
      const p = ev.payload || {};
      const t = state.transfers.get(p.xferId);
      if (t) {
        t.status = "完成";
        t.progress = 1;
        upsertTransfer(t);
      }
      const isMedia = /^(image|video)\//.test(p.mime || "");
      pushMessage({
        kind: isMedia ? "media" : "file",
        who: state.peer ? state.peer.name : "对方",
        me: false,
        name: p.name,
        size: p.size,
        mime: p.mime,
        url: fileSrc(p.path),
        path: p.path || "",
        status: "完成",
      });
    });

    // 对端暂停/继续：本机发送循环跟着停，界面显示「对方已暂停」
    await listen("transfer-paused", (ev) => {
      const p = ev.payload || {};
      const t = state.transfers.get(p.xferId);
      if (!t) return;
      t.remotePaused = !!p.paused;
      renderTransfers();
      toast(p.paused ? "对方暂停了传输" : "对方继续了传输", p.paused ? "err" : "ok");
    });

    // 对端取消：立刻停手并标记，避免继续推无用的块
    const seenCancel = new Set();
    await listen("transfer-cancelled", (ev) => {
      const p = ev.payload || {};
      const key = p.xferId || "";
      const t = state.transfers.get(key);
      // 同一笔传输只处理一次：对端取消后，队列里残留的块如果还引出取消帧，
      // 以前会把提示刷满整屏。
      if (key && seenCancel.has(key)) return;
      if (key) seenCancel.add(key);
      if (t && t.status !== "完成") {
        t.status = "已取消";
        t.cancelled = true;
        t.paused = false;
        t.remotePaused = false;
        renderTransfers();
      } else {
        return;
      }
      toast("对方取消了传输", "err");
    });

    await listen("link-budget", (ev) => {
      const p = ev.payload || {};
      const box = $("linkBudget");
      if (!box) return;
      const n = p.others || 0;
      const rate = p.rate || 0;
      const manual = state.linkRate || 0;
      if (!state.connected) {
        box.textContent = "未连接，暂不限速";
      } else if (rate > 0) {
        const why =
          manual === 1
            ? "已手动限制"
            : n > 0
              ? `检测到 ${n} 个其它蓝牙设备（键鼠/耳机）`
              : "按对端条件限制";
        box.textContent =
          `${why}，大文件传输限制在 ${Math.round(rate / 1024)} KB/s，` +
          `给键鼠让出带宽`;
      } else {
        box.textContent = manual === 1
          ? "已关闭限速，传输会占满蓝牙带宽"
          : "没有其它蓝牙设备占用，传输不限速";
      }
    });

    await listen("proxy-peer-sync", (ev) => {
      applyProxySnapshot(ev.payload);
      renderProxy();
      if (state.proxy.peer.length) toast("对方同步了代理配置");
    });

    await listen("input-sync-changed", (ev) => {
      const p = ev.payload || {};
      state.syncEnabled = !!p.enabled;
      if (p.side) state.layoutSide = p.side;
      renderSync();
    });

    await listen("error", (ev) => {
      const p = ev.payload || {};
      toast(p.message || "发生错误", "err");
    });
  }

  // ============ 启动 ============
  async function boot() {
    bind();
    await bindBackendEvents();

    if (state.nickname) $("nicknameInput").value = state.nickname;

    try {
      const info = await invoke("app_info");
      if (info) {
        state.platform = info.platform === "preview" ? "浏览器预览" : info.platform;
        state.actualDownloadDir = info.downloadDir || "";
        state.logPath = info.logPath || "";
        if (!state.downloadDir && info.downloadDir) {
          state.downloadDir = info.downloadDir;
          localStorage.setItem("bl.downloadDir", info.downloadDir);
        }
        $("setDownloadDir").value = state.downloadDir || info.downloadDir || "";
        $("logPath").value = info.logPath || "";
        $("selfPlatform").textContent = state.platform;
        if (info.platform === "preview") {
          $("connectTip").textContent =
            "当前为浏览器预览模式：界面可交互，蓝牙与文件传输为模拟。在 Tauri 中运行即连接真实设备。";
        }
      }
    } catch (e) {
      /* 忽略：预览模式下也用默认文案 */
    }

    // 入口端口与本机代理清单在启动时就拉一次，不用等用户点进页面
    try {
      applyProxySnapshot(await invoke("proxy_status"));
      renderProxy();
    } catch (_) { /* 预览模式忽略 */ }

    showConnect();

    // 浏览器预览模式下暴露少量调试接口，便于演示与会话调试
    if (!IS_TAURI) {
      window.__BL = { state, pushMessage, sysNote, onConnected, renderAll, setPage };
    }
  }

  boot();
})();
