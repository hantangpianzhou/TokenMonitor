// ==UserScript==
// @name         Trae 用量明细 - Token 详情查看器
// @namespace    http://tampermonkey.net/
// @version      5.0.5
// @description  在"用量明细"标题旁加按钮，弹窗展示积分趋势柱状图与统计（积分/金额）；数据持久化到 IndexedDB，切换范围优先读本地、增量拉取最新，减少请求；支持按模型统计与积分占比、趋势柱状图点击下钻明细；UI 层基于 Preact 10 + htm 渲染
// @author       zf
// @match        https://www.trae.cn/*
// @icon         https://www.trae.cn/favicon.ico
// @require      https://registry.npmmirror.com/preact/10.27.2/files/dist/preact.umd.js
// @require      https://registry.npmmirror.com/preact/10.27.2/files/hooks/dist/hooks.umd.js
// @require      https://registry.npmmirror.com/htm/3.1.1/files/dist/htm.umd.js
// @run-at       document-end
// @updateURL    https://gitee.com/blb19900404/tampermonkey/raw/master/script/trae-token-viewer.user.js
// @downloadURL  https://gitee.com/blb19900404/tampermonkey/raw/master/script/trae-token-viewer.user.js
// ==/UserScript==

/// <reference path="./trae-token-viewer.types.d.ts" />
/** Tampermonkey 脚本：Trae 用量明细查看器 */

(async function () {
  'use strict';

  /* ===================== 配色 ===================== */

  /** 共享色板：各模型占比条配色从中选取且互不重复（按名称哈希取色）。 */
  const SHARE_PALETTE = [
    '#d65d51', '#d68f51', '#d6bc51', '#c5d651', '#7ed651', '#51d67e', '#51d6b5',
    '#51cbd6', '#519fd6', '#5179d6', '#5651d6', '#8251d6', '#bc51d6', '#d651bc', '#d65189',
    '#b6354f', '#b65535', '#b68735', '#b6b235', '#7ab635', '#35b640', '#35b67a',
    '#35b6ab', '#3596b6', '#356bb6', '#3546b6', '#4f35b6', '#8035b6', '#b635b6', '#b63580',
    '#a470cd', '#cd8270', '#cd70b4', '#cd7085', '#cdb170', '#aecd70', '#a6693a',
    '#b62b2b', '#3a74a6', '#8da63a', '#a63a65', '#a6983a', '#3a50a6', '#708bcd', '#a63a98',
    '#3aa682', '#626ada', '#cd9b70', '#3a9fa6', '#a63e3a', '#70b7cd', '#da626e',
    '#cdc670', '#ca70cd', '#70cd98', '#a2d241', '#9c51c2', '#653aa6', '#62dace',
    '#b6702b',
  ];

  /** Auto 模式（model_name 为空）的固定配色 */
  const AUTO_COLOR = '#35b6ab';

  /* ===================== 纯工具方法 ===================== */

  /* ---- 格式化 ---- */

  const pad2 = (v) => String(v).padStart(2, '0');

  /** 千分位格式化：整数部分加千分位，最多保留 5 位小数（去尾零）；Intl 原生格式化器取代 toFixed + 双正则（渲染热路径开销更低） */
  const numberFmt = new Intl.NumberFormat('en-US', { maximumFractionDigits: 5 });
  const formatNumber = (n) => (n == null || Number.isNaN(n) ? '0' : numberFmt.format(n));

  /** 秒级时间戳 → "YYYY/MM/DD HH:MM:SS"（本地时区，h23 24 小时制） */
  const dtFmt = new Intl.DateTimeFormat('zh-CN', {
    year: 'numeric', month: '2-digit', day: '2-digit',
    hour: '2-digit', minute: '2-digit', second: '2-digit',
    hourCycle: 'h23',
  });
  const formatDateTime = (ts) => (ts ? dtFmt.format(new Date(ts * 1000)) : null);

  /* ---- 日期/时间（原生 Date，不依赖 Temporal，兼容所有 Chromium 版本） ---- */

  const dayStartFromDate = (d) => {
    const nd = new Date(d.getTime());
    nd.setHours(0, 0, 0, 0);
    return nd;
  };

  const getDayKey = (d) =>
    `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`;

  /** 自然周起点（周一 00:00:00） */
  const getWeekStart = (d) => {
    const offset = (d.getDay() + 6) % 7;
    const nd = dayStartFromDate(d);
    nd.setDate(nd.getDate() - offset);
    return nd;
  };

  const getDaysInRange = (start, end) => {
    /** @type {string[]} */
    const days = [];
    const last = dayStartFromDate(new Date(end * 1000));
    for (let cur = dayStartFromDate(new Date(start * 1000)); cur <= last; cur.setDate(cur.getDate() + 1)) {
      days.push(getDayKey(cur));
    }
    return days;
  };

  /** 最近 N 天的时间范围（从 N-1 天前的 00:00:00 到今天 23:59:59，秒级）；N=1 即今天 */
  const getNDaysRange = (days) => {
    const end = new Date();
    end.setHours(23, 59, 59, 0);
    const start = dayStartFromDate(end);
    start.setDate(start.getDate() - (days - 1));
    return { start: Math.floor(start.getTime() / 1000), end: Math.floor(end.getTime() / 1000) };
  };

  /** 根据日期字符串获取时间范围；直接 parse 得到 UTC 时间会有时区偏差，按本地时区构造 */
  const getDateRangeByString = (startStr, endStr) => {
    /** @type {(s: string, h: number, mi: number, sec: number) => number} */
    const toEpoch = (s, h, mi, sec) => {
      const [y, m, d] = s.split('-').map(Number);
      return Math.floor(new Date(y, m - 1, d, h, mi, sec, 0).getTime() / 1000);
    };
    return { start: toEpoch(startStr, 0, 0, 0), end: toEpoch(endStr, 23, 59, 59) };
  };

  /* ---- 网络/异步辅助 ---- */

  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  /** 重试退避延迟：500ms / 1500ms / 4500ms ... */
  const backoffDelay = (attempt) => 500 * Math.pow(3, attempt - 1);

  /** 请求超时（毫秒）：请求悬挂时主动中止，避免 loading 态无限等待 */
  const FETCH_TIMEOUT_MS = 20 * 1000;

  /** 带超时的 fetch：超时抛 AbortError（DOMException），调用方按网络错误进入重试；finally 清理定时器 */
  const fetchWithTimeout = (url, options) => {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), FETCH_TIMEOUT_MS);
    return fetch(url, { ...options, signal: controller.signal })
      .finally(() => clearTimeout(timer));
  };

  /* ---- 其他 ---- */

  /** 未知 usage_source 的去重告警集合（脚本生命周期内每个值只 warn 一次） */
  const warnedUnknownSources = new Set();

  const getProductLabel = (src) => {
    const map = { 0: 'TRAE', 1: 'TraeWork', 2: 'TraeWork', 3: 'TraeMobile' };
    if (map[src] !== undefined) return map[src];
    if (!warnedUnknownSources.has(src)) {
      warnedUnknownSources.add(src);
      console.warn('[Trae Token] 发现未知的 usage_source:', src, '已用 Source-<n> 占位');
    }
    return `Source-${src}`;
  };

  const AXIS_STEP_FRACS = [1, 2, 2.5, 5];

  /** 自适应 Y 轴上限（4 等分）：步长 = max/4 吸附到 {1,2,2.5,5}×10^n，上限 = 步长×4。 */
  const niceAxisMax = (max) => {
    if (!(max > 0)) return 1;
    const roughStep = max / 4;
    const exp = Math.floor(Math.log10(roughStep));
    let base = Math.pow(10, exp);
    let frac = roughStep / base;
    if (frac < 1) {
      base /= 10;
      frac = roughStep / base;
    }
    const stepFrac = AXIS_STEP_FRACS.find((f) => frac <= f * (1 + 1e-9)) ?? 10;
    return Number((stepFrac * base * 4).toPrecision(12));
  };

  /* ===================== IndexedDB 持久化层 ===================== */

  const DB_NAME = 'trae-token-viewer';
  /** v2：usage 增加 [uid, day] 复合索引 */
  const DB_VERSION = 2;

  /** 数据库连接（懒加载、全局复用） */
  let dbPromise = null;

  /** 等待事务结束（complete resolve；error / abort reject，避免 Promise 悬挂） */
  const txAsPromise = (tx) => new Promise((resolve, reject) => {
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
    tx.onabort = () => reject(tx.error || new Error('IndexedDB transaction aborted'));
  });

  /** 打开数据库（懒加载）：usage 主键 id=uid#session_id，另有 meta 表 */
  const openDB = () => {
    if (dbPromise) return dbPromise;
    dbPromise = new Promise((resolve, reject) => {
      const req = indexedDB.open(DB_NAME, DB_VERSION);
      req.onupgradeneeded = () => {
        const db = req.result;
        if (!db.objectStoreNames.contains('usage')) {
          const st = db.createObjectStore('usage', { keyPath: 'id' });
          st.createIndex('by_uid_day', ['uid', 'day'], { unique: false });
        } else {
          const st = req.transaction.objectStore('usage');
          if (!st.indexNames.contains('by_uid_day')) {
            st.createIndex('by_uid_day', ['uid', 'day'], { unique: false });
          }
        }
        if (!db.objectStoreNames.contains('meta')) {
          db.createObjectStore('meta', { keyPath: 'key' });
        }
      };
      req.onsuccess = () => {
        const db = req.result;
        db.onclose = () => {
          dbPromise = null;
        };
        db.onversionchange = () => {
          db.close();
          dbPromise = null;
        };
        resolve(db);
      };
      req.onerror = () => reject(req.error);
    });
    dbPromise.catch(() => {
      dbPromise = null;
    });
    return dbPromise;
  };

  /** 读取指定用户的"已完成日期"集合（已从后端获取过数据的日期；今天永远不算已完成） */
  const getCompletedDays = async (uid) => {
    const db = await openDB();
    const tx = db.transaction('meta', 'readonly');
    const req = tx.objectStore('meta').get('completed_days:' + uid);
    await txAsPromise(tx);
    const meta = req.result || null;
    return new Set(meta && Array.isArray(meta.days) ? meta.days : []);
  };

  /** 批量写入用量记录（按 id 去重 upsert，附加 id / uid / day 索引字段） */
  const bulkPutUsage = async (items, uid) => {
    if (!items.length) return;
    const db = await openDB();
    const tx = db.transaction('usage', 'readwrite');
    const st = tx.objectStore('usage');
    for (const item of items) {
      if (!item || !item.session_id) continue;
      const t = item.usage_time || 0;
      const day = getDayKey(new Date(t * 1000));
      st.put({
        ...item,
        /** 主键：用户 + 会话，跨账号不冲突 */
        id: uid + '#' + item.session_id,
        uid,
        day,
      });
    }
    await txAsPromise(tx);
  };

  /** 读取指定用户、指定时间范围（整天边界）内的用量记录（走 [uid, day] 复合索引区间查询） */
  const getUsageByTimeRange = async (uid, start, end) => {
    const db = await openDB();
    const startDay = getDayKey(new Date(start * 1000));
    const endDay = getDayKey(new Date(end * 1000));
    const tx = db.transaction('usage', 'readonly');
    const range = IDBKeyRange.bound([uid, startDay], [uid, endDay]);
    const req = tx.objectStore('usage').index('by_uid_day').getAll(range);
    await txAsPromise(tx);
    return req.result || [];
  };

  /** 把指定日期标记为"已完成"（传入 knownSet 可省一次读库） */
  const markDaysCompleted = async (uid, dates, knownSet) => {
    if (!dates.length) return;
    const set = knownSet || (await getCompletedDays(uid));
    let changed = false;
    for (const d of dates) {
      if (!set.has(d)) {
        set.add(d);
        changed = true;
      }
    }
    if (!changed) return;
    const db = await openDB();
    const tx = db.transaction('meta', 'readwrite');
    tx.objectStore('meta').put({ key: 'completed_days:' + uid, uid, days: Array.from(set) });
    await txAsPromise(tx);
  };

  /** 记录的所有数据行：多条分组明细时拆行，否则返回主行本身 */
  const linesOf = (r) => r.details || [r];

  const previewText = (r) => r.previewFull || '';

  /* ===================== 全局状态 ===================== */

  /** 登录态/用户信息接口（cookie 鉴权，返回 UserID，用于多租户隔离） */
  const API_LOGIN = 'https://api.trae.cn/cloudide/api/v3/trae/CheckLogin';

  /** 极简响应式 store：state 顶层属性赋值自动调度订阅者（同微任务内合并为一次通知） */
  const createStore = (initial) => {
    const listeners = new Set();
    let scheduled = false;
    const flush = () => {
      scheduled = false;
      listeners.forEach((fn) => fn());
    };
    return {
      state: new Proxy(initial, {
        set(target, key, value) {
          if (target[key] === value) return true;
          target[key] = value;
          if (!scheduled) {
            scheduled = true;
            queueMicrotask(flush);
          }
          return true;
        },
      }),
      subscribe: (fn) => {
        listeners.add(fn);
        return () => listeners.delete(fn);
      },
    };
  };

  /** 弹窗 UI 状态（响应式 store，声明式渲染的数据源）；组件经 useStoreKeys(uiStore, ...) 按字段订阅 */
  const uiStore = createStore({
    modalOpen: false,
    loading: false,
    error: null,
    /** 未来 72h 内将过期的剩余积分，分桶 [24h, 24~48h, 48~72h]（consumeEntitlementData 写入，全 0 不展示） */
    expiringCredits: [0, 0, 0],
    /** 无鉴权、展示本地缓存数据（可能非最新） */
    authStale: false,
    /** IndexedDB 读取失败，本次降级为纯网络拉取且不持久化 */
    idbUnavailable: false,
    pickerOpen: false,
    /** 主弹窗内嵌趋势图持有的行数据引用（与 tableRowsCache 同步，弹窗关闭即释放） */
    chartRows: null,
    /** 当前选中的时间范围类型 */
    currentRangeType: 'today',
    /** 自定义时间范围的起止日期（YYYY-MM-DD 格式字符串） */
    customDateStart: '',
    customDateEnd: '',
    /** 积分趋势柱状图的聚合维度，默认按天 */
    trendGranularity: 'day',
    /** 趋势图下钻状态：当前选中的桶 key（天/周/月），空串表示未选中 */
    drillDownKey: '',
    /** 下钻明细当前页：换桶/重开弹窗时回到第 1 页（越界在翻页处钳制） */
    drillPage: 1,
  });
  /** 弹窗 UI 状态对象（Proxy，渲染期直接读字段）；分页状态收在 App 的 useState 经 props 下发。 */
  const { state: ui } = uiStore;

  /** 时间范围配置（唯一真相源）：按钮短标签 / 加载提示长标签 / 起止算子合一 */
  const TIME_RANGE_OPTIONS = [
    { key: 'today', shortLabel: '今天', label: '今天', compute: () => getNDaysRange(1) },
    { key: '7days', shortLabel: '7天', label: '最近7天', compute: () => getNDaysRange(7) },
    { key: '30days', shortLabel: '30天', label: '最近30天', compute: () => getNDaysRange(30) },
    { key: 'custom', shortLabel: '自定义', label: '自定义', compute: null },
  ];

  /** 日历弹窗状态（响应式）：year/month 当前显示年月，pickStart/pickEnd 选择中的起止日期（YYYY-MM-DD） */
  const calendarStore = createStore({
    year: new Date().getFullYear(),
    month: new Date().getMonth(),
    pickStart: '',
    pickEnd: '',
  });
  const { state: calendarState } = calendarStore;

  /** 当前时间范围的内存缓存：Map<session_id, UsageItem>；全量历史持久化在 IndexedDB，切范围时加载至此。 */
  const currentCache = new Map();

  /** 表格行数据缓存：数据源变化后由 rebuildTableCache 重建，供汇总/分组/趋势图直接读取 */
  let tableRowsCache = [];

  /** 数值统计字段（合计行与分组聚合共用的累加口径，须与 toRow 输出的字段对齐） */
  const SUM_FIELDS = ['credits', 'cost'];

  /** 生成全 0 的统计对象（tableSumCache 初始占位与各处累加初值） */
  const zeroSum = () => Object.fromEntries(SUM_FIELDS.map((f) => [f, 0]));

  /** 表格合计统计缓存（与 tableRowsCache 同步重建，供「按模型统计」标题合计文字读取） */
  let tableSumCache = zeroSum();

  /** 单条记忆化：key 数组浅相等时复用上次结果，reset() 释放缓存结果 */
  const memoLast = (compute) => {
    let lastKey = null;
    let lastVal;
    const fn = (...key) => {
      if (lastKey && lastKey.length === key.length && key.every((v, i) => v === lastKey[i])) return lastVal;
      lastKey = key;
      lastVal = compute(...key);
      return lastVal;
    };
    fn.reset = () => {
      lastKey = null;
      lastVal = undefined;
    };
    return fn;
  };

  /** 按模型分组统计缓存（与 tableRowsCache 同步重建，供 GroupStats 直接读取） */
  let tableModelGroupsCache = [];

  /** 下钻明细每页条数（固定 20 条/页，分页取代原「仅展示前 N 条」折叠） */
  const DRILL_PAGE_SIZE = 20;

  let savedAuth = '';

  /** 当前登录用户 ID（CheckLogin 返回的 UserID，用于 IndexedDB 多租户隔离） */
  let currentUid = '';

  /** 上次 CheckLogin 成功的时间戳（毫秒）；用于给身份校验加节流 */
  let uidCheckedAt = 0;
  /** 身份校验节流窗口（毫秒）：自动刷新 / 反复开弹窗不必每次都请求 CheckLogin */
  const UID_RECHECK_INTERVAL = 60 * 1000;

  /** 尚未落库的持久化任务：切换账号 / 凭据失效时整批丢弃，避免旧账号数据写进新账号的命名空间 */
  const pendingPersist = new Set();

  /* ===================== 数据操作 ===================== */

  /** 写入内存缓存（按 session_id 去重）；IndexedDB 持久化由 fetchData 统一 bulkPutUsage */
  const cacheItem = (item) => {
    if (!item || !item.session_id) return;
    currentCache.set(item.session_id, item);
  };

  /** CheckLogin 获取当前登录用户 ID（cookie 鉴权，无需 Authorization） */
  const fetchUserId = async () => {
    const res = await fetchWithTimeout(API_LOGIN, {
      method: 'POST',
      headers: {
        accept: 'application/json, text/plain, */*',
        'content-type': 'application/json',
      },
      body: JSON.stringify({ GetNickNameEditStatus: true }),
      credentials: 'include',
    });
    if (!res.ok) throw new Error('CheckLogin 请求失败，状态码：' + res.status);
    const data = await res.json();
    if (!data || !data.Result || data.Result.IsLogin !== true || !data.Result.UserID) {
      const err = new Error('未登录或无法获取 UserID');
      err.name = 'NotLoginError';
      throw err;
    }
    return String(data.Result.UserID);
  };

  /* ===================== 网络拦截（单套补丁：权益监听 + Authorization 获取） ===================== */

  /** 命中的权益接口路径片段：页面请求时顺带统计 72h 内到期积分（按 24/48/72h 分桶） */
  const ENTITLEMENT_URL_MARK = 'user_current_entitlement_list';

  /** 解析权益接口响应，统计未来 72h 内到期的剩余积分（剩余 = credits_limit - 已用） */
  const consumeEntitlementData = (data) => {
    if (!data || !Array.isArray(data.user_entitlement_pack_list)) return;
    const now = Math.floor(Date.now() / 1000);
    const DAY = 24 * 3600;
    const buckets = [0, 0, 0];
    for (const pack of data.user_entitlement_pack_list) {
      const expireAt = Number(pack?.expire_time || pack?.entitlement_base_info?.end_time);
      if (!Number.isFinite(expireAt) || expireAt < now || expireAt > now + 3 * DAY) continue;
      const limit = Number(pack?.entitlement_base_info?.quota?.credits_limit);
      if (!Number.isFinite(limit)) continue;
      const remain = limit - (Number(pack?.usage?.credits_amount) || 0);
      if (remain <= 0) continue;
      buckets[Math.min(Math.floor((expireAt - now) / DAY), 2)] += remain;
    }
    if (buckets.some((v, i) => v !== ui.expiringCredits[i])) ui.expiringCredits = buckets;
  };

  const originalXhrOpen = XMLHttpRequest.prototype.open;
  const originalXhrSend = XMLHttpRequest.prototype.send;
  const originalSetRequestHeader = XMLHttpRequest.prototype.setRequestHeader;

  /** 是否在捕获 Authorization：拿到凭据后置 false，后续请求不再解析 headers。 */
  let intercepting = false;

  /** 换号后正在等待页面带出新凭据：拿到即自动补拉一次，免去用户手动重试 */
  let awaitingAuthAfterSwitch = false;

  /** 采信非空凭据并停止捕获（空值不采信，避免误拆拦截） */
  const captureAuth = (auth) => {
    if (!intercepting || !auth) return;
    savedAuth = auth;
    intercepting = false;
    if (awaitingAuthAfterSwitch) {
      awaitingAuthAfterSwitch = false;
      /** 弹窗还开着就自动补拉新账号数据（异步触发，避免在 XHR 补丁内同步重入） */
      if (ui.modalOpen) setTimeout(() => { if (ui.modalOpen) reloadFromFirstPage(); }, 0);
    }
  };

  /** XHR 补丁：open 记录 URL，send 命中权益接口时挂 loadend 读响应；setRequestHeader 捕获 Authorization */
  XMLHttpRequest.prototype.open = function (method, url) {
    this.__ttvEntUrl = String(url ?? '');
    return originalXhrOpen.apply(this, arguments);
  };
  XMLHttpRequest.prototype.send = function () {
    if ((this.__ttvEntUrl || '').includes(ENTITLEMENT_URL_MARK)) {
      this.addEventListener('loadend', function () {
        if (this.status < 200 || this.status >= 300) return;
        let data = this.response;
        if (typeof data === 'string') {
          try {
            data = JSON.parse(data);
          } catch (e) { return; /* 响应体非 JSON，忽略 */ }
        }
        consumeEntitlementData(data);
      });
    }
    return originalXhrSend.apply(this, arguments);
  };
  XMLHttpRequest.prototype.setRequestHeader = function (name, value) {
    if (intercepting && typeof name === 'string' && name.toLowerCase() === 'authorization') {
      captureAuth(value);
    }
    return originalSetRequestHeader.apply(this, arguments);
  };

  intercepting = true;

  /* ===================== 定位"用量明细"标题 ===================== */

  /** 上次命中的"用量明细"标题元素，SPA 复用同一节点时省去全量遍历 */
  let cachedTitleElement = null;

  /** 查找满足文本条件的叶子元素：跳过脚本注入的 ttv- 子树，仅匹配无子元素的节点（文本已 trim） */
  const findLeafElement = (match) => {
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT, {
      acceptNode(node) {
        if (node.id && node.id.startsWith('ttv-')) return NodeFilter.FILTER_REJECT;
        if (node.children.length === 0 && match((node.textContent || '').trim())) {
          return NodeFilter.FILTER_ACCEPT;
        }
        return NodeFilter.FILTER_SKIP;
      },
    });
    return /** @type {HTMLElement|null} */ (walker.nextNode());
  };

  /** 查找页面上文本为"用量明细"的元素：优先复用上次命中（校验仍挂载且文本未变）；未命中时全量遍历 */
  const findTitleElement = () => {
    if (
      cachedTitleElement?.isConnected &&
      (cachedTitleElement.textContent || '').trim() === '用量明细'
    ) {
      return cachedTitleElement;
    }
    cachedTitleElement = findLeafElement((text) => text === '用量明细');
    return cachedTitleElement;
  };

  /* ===================== 按钮注入 ===================== */

  /** 注入按钮：独立一行插在"用量明细"标题行与筛选行之间；找不到按钮才创建；找不到标题则等下次 mutation */
  const injectButton = () => {
    if (document.getElementById('ttv-trigger-btn')) return false;
    if (!location.pathname.startsWith('/dashboard')) return false;
    const title = findTitleElement();
    if (!title || !title.parentElement) return false;

    const btn = document.createElement('button');
    btn.id = 'ttv-trigger-btn';
    btn.className = 'ttv-btn rounded py-1 px-3';
    btn.textContent = '查看积分趋势';
    btn.addEventListener('click', openModal);

    title.parentElement.insertAdjacentElement('afterend', btn);
    return true;
  }

  /* ===================== 数据获取 ===================== */

  /** 当前时间范围的起止时间戳；custom 未选日期时回退 today（handleRangeClick 会先补默认日期，此处仅兜底） */
  const getCurrentTimeRange = () => {
    if (ui.currentRangeType === 'custom' && ui.customDateStart && ui.customDateEnd) {
      return {
        ...getDateRangeByString(ui.customDateStart, ui.customDateEnd),
        label: `${ui.customDateStart} 至 ${ui.customDateEnd}`,
      };
    }
    const opt = TIME_RANGE_OPTIONS.find((o) => o.key === ui.currentRangeType) || TIME_RANGE_OPTIONS[0];
    return { ...opt.compute(), label: opt.label };
  };

  /** 401 触发：清空 savedAuth 与 UserID（可能是退出登录/切换账号），重新开启捕获等下一次请求带出凭据 */
  const invalidateAuth = () => {
    savedAuth = '';
    currentUid = '';
    uidCheckedAt = 0;
    intercepting = true;
    resetAccountScopedState();
  }

  /** 丢弃与账号绑定的内存态与待落库任务（换号 / 凭据失效时调用），IndexedDB 中各账号数据仍按 uid 隔离保留 */
  const resetAccountScopedState = () => {
    currentCache.clear();
    tableRowsCache = [];
    tableSumCache = zeroSum();
    tableModelGroupsCache = [];
    ui.chartRows = null;
    ui.drillDownKey = '';
    ui.drillPage = 1;
    lastEmptyTodayCheckAt = 0;
    pendingPersist.clear();
  }

  /**
   * 确认当前登录身份（cookie 鉴权）：页面内切换账号后，旧 Authorization 往往仍然有效、不会触发 401，
   * 只靠 401 无法感知换号，必须主动核对，否则会读/写上一个账号的 IndexedDB 数据。
   * @param {boolean} force true 时无视节流强制校验（打开弹窗、手动刷新、切回页面时）
   */
  const ensureCurrentUid = async (force) => {
    if (currentUid && !force && Date.now() - uidCheckedAt < UID_RECHECK_INTERVAL) return;
    let uid;
    try {
      uid = await fetchUserId();
    } catch (e) {
      /** 未登录是明确的身份变化，必须抛出让上层进入错误态；网络类失败且已有旧身份时降级沿用，避免校验请求偶发失败阻断整个加载 */
      if (e && e.name === 'NotLoginError') throw e;
      if (currentUid) {
        console.warn('[Trae Token] 身份校验请求失败，沿用已记录的 UserID 继续加载', e);
        return;
      }
      throw e;
    }
    uidCheckedAt = Date.now();
    if (currentUid && uid !== currentUid) {
      console.warn('[Trae Token] 检测到账号切换，已丢弃上一账号的本地缓存与待写入任务');
      /** 旧凭据属于上一账号：清空并重新开启捕获，页面下一次请求带出新凭据后自动补拉 */
      savedAuth = '';
      intercepting = true;
      awaitingAuthAfterSwitch = true;
      resetAccountScopedState();
    }
    currentUid = uid;
  }

  /** 请求指定页的用量数据（带重试）：401 抛 AuthExpiredError；5xx / 429 / 网络错误指数退避重试；其余 4xx 直接抛错。 */
  const fetchPage = async (start, end, pageNum, pageSize) => {
    const body = JSON.stringify({
      start_time: start,
      end_time: end,
      page_size: pageSize,
      page_num: pageNum,
      usage_type: [7],
    });

    const maxAttempts = 3;

    for (let attempt = 1; attempt <= maxAttempts; attempt++) {
      try {
        const response = await fetchWithTimeout('https://api.trae.cn/trae/api/v1/pay/query_user_usage_group_by_session', {
          method: 'POST',
          headers: {
            'accept': 'application/json, text/plain, */*',
            'content-type': 'application/json',
            'authorization': savedAuth,
          },
          body,
          credentials: 'include',
        });

        if (response.status === 401) {
          invalidateAuth();
          const err = new Error('Authorization 已过期，请刷新页面后重试');
          err.name = 'AuthExpiredError';
          throw err;
        }

        if (response.ok) {
          /** @type {UsageResponse} */
          const data = await response.json();
          const list = Array.isArray(data.user_usage_group_by_sessions) ? data.user_usage_group_by_sessions : [];
          const numericTotal = Number(data.total);
          const safeTotal = Number.isFinite(numericTotal) && numericTotal > 0 ? Math.floor(numericTotal) : 0;
          return { list, total: safeTotal };
        }

        if ((response.status >= 500 || response.status === 429) && attempt < maxAttempts) {
          await sleep(backoffDelay(attempt));
          continue;
        }

        throw new Error('请求失败，状态码：' + response.status);
      } catch (e) {
        if (e && /** @type {Error} */ (e).name === 'AuthExpiredError') throw e;

        /** AbortError = 超时中止，与网络错误（TypeError）同等进入退避重试 */
        if ((e instanceof TypeError || (e && e.name === 'AbortError')) && attempt < maxAttempts) {
          await sleep(backoffDelay(attempt));
          continue;
        }
        throw e;
      }
    }
    throw new Error('请求失败：重试次数已用尽');
  }

  /** 单次翻页的绝对上限：接口 total 异常或页码越界返回重复页时，仍保证循环必然终止 */
  const MAX_PAGES_PER_FETCH = 200;

  /** 逐页请求所有分页数据（全量与增量共用）：不传 localKeys 时全量翻到底；传 localKeys 时增量模式 */
  const fetchPagedItems = async (start, end, pageSize, localKeys) => {
    /** 本页是否与本地数据重叠（增量模式） */
    const overlapsLocal = (list) => !!localKeys && list.some((item) => item && item.session_id && localKeys.has(item.session_id));
    /** @type {UsageItem[]} */
    const fetchedItems = [];
    /** 本次抓取已见过的 session_id：识别「页码越界仍返回同一页」的无进展翻页 */
    const seenKeys = new Set();
    let total = 0;
    let fetchedCount = 0;
    /** 上一页是否与本地重叠（连续重叠即停） */
    let prevOverlapped = false;
    let reachedMaxPages = false;

    for (let pageNum = 1; pageNum <= MAX_PAGES_PER_FETCH; pageNum++) {
      const { list, total: pageTotal } = await fetchPage(start, end, pageNum, pageSize);
      if (pageNum === 1) total = pageTotal;
      fetchedCount += list.length;
      fetchedItems.push(...list);
      /** @type {string[]} */
      const pageKeys = list.map((item) => item && item.session_id).filter(Boolean);
      const newKeyCount = pageKeys.filter((k) => !seenKeys.has(k)).length;
      pageKeys.forEach((k) => seenKeys.add(k));
      const overlapped = overlapsLocal(list);
      if (list.length < pageSize || fetchedCount >= total || (prevOverlapped && overlapped)) break;
      if (pageKeys.length > 0 && newKeyCount === 0) {
        console.warn('[Trae Token] 第 ' + pageNum + ' 页无新增记录，疑似接口重复返回，已提前终止翻页');
        break;
      }
      prevOverlapped = overlapped;
      if (pageNum === MAX_PAGES_PER_FETCH) {
        reachedMaxPages = true;
        break;
      }
      await sleep(500);
    }
    if (reachedMaxPages) {
      console.warn('[Trae Token] 翻页达到上限 ' + MAX_PAGES_PER_FETCH + ' 页（total=' + total + '），已强制终止');
    }

    return fetchedItems;
  }

  /** 持久化失败降级：数据已在内存缓存可正常展示，持久化失败不应让整次加载进入错误态 */
  const persistQuietly = (promise, label) => promise.catch((e) => console.warn('[Trae Token] ' + label + '，已降级为仅内存缓存', e));

  /** 登记一个持久化任务：执行时若已被丢弃（期间切换过账号）则跳过写入 */
  const persistTask = (label, run) => {
    const task = {};
    pendingPersist.add(task);
    persistQuietly(
      Promise.resolve().then(() => (pendingPersist.has(task) ? run() : null)),
      label
    ).finally(() => pendingPersist.delete(task));
  };

  /** 最近一次「增量拉取今日 0 条」的时间戳；0 表示最近一次有新数据或未做过增量拉取 */
  let lastEmptyTodayCheckAt = 0;
  /** 今日无记录时的自动刷新抑制窗口（毫秒）：切回页面时无需每隔几秒重复确认一次空数据 */
  const EMPTY_TODAY_COOLDOWN = 30 * 1000;

  /**
   * 获取当前时间范围的用量数据（IndexedDB 优先，按"已完成日期"决定是否请求后端）
   * @param {boolean} forceRefresh 强制全量拉取
   * @param {boolean} verifyIdentity 强制核对登录身份（打开弹窗 / 手动刷新 / 切回页面时传 true）
   */
  const fetchData = async (forceRefresh, verifyIdentity) => {
    ui.authStale = false;
    ui.idbUnavailable = false;

    await ensureCurrentUid(verifyIdentity);

    /** 本次加载归属的账号：期间若发生换号（currentUid 变化），结果与落库一律丢弃 */
    const uidAtStart = currentUid;
    const isStale = () => currentUid !== uidAtStart;

    const { start, end } = getCurrentTimeRange();
    const pageSize = 50;

    /** IndexedDB 本次是否可读（失败时已完成日期同样视为空集合） */
    let idbAvailable = true;
    /** @type {UsageItem[]} */
    let localList = [];
    try {
      localList = await getUsageByTimeRange(uidAtStart, start, end);
    } catch (e) {
      idbAvailable = false;
      ui.idbUnavailable = true;
      console.warn('[Trae Token] IndexedDB 读取失败，已降级为纯网络拉取（本次数据不持久化）', e);
    }
    if (isStale()) return [];
    currentCache.clear();
    localList.forEach(cacheItem);

    const todayStr = getDayKey(new Date());
    const rangeDays = getDaysInRange(start, end);
    let completedSet = new Set();
    if (idbAvailable) {
      try {
        completedSet = await getCompletedDays(uidAtStart);
      } catch (e) {
        ui.idbUnavailable = true;
        console.warn('[Trae Token] 已完成日期读取失败，已降级为全量拉取', e);
      }
    }
    /** 范围内未完成的日期：今天永远未完成 + 不在已完成集合中的天 */
    const pendingDays = rangeDays.filter((d) => d === todayStr || !completedSet.has(d));

    if (pendingDays.length === 0 && !forceRefresh) {
      return Array.from(currentCache.values());
    }

    if (!savedAuth) {
      if (currentCache.size > 0) {
        ui.authStale = true;
        return Array.from(currentCache.values());
      }
      const err = new Error('未获取到 Authorization，请先在页面上操作加载数据');
      err.name = 'AuthMissingError';
      throw err;
    }

    const hasUnverifiedHistory = pendingDays.some((d) => d !== todayStr);

    if (forceRefresh || hasUnverifiedHistory) {
      lastEmptyTodayCheckAt = 0;
      const allList = await fetchPagedItems(start, end, pageSize);
      if (isStale()) return [];
      currentCache.clear();
      allList.forEach(cacheItem);
      persistTask('IndexedDB 写入失败', () => (isStale() ? null : bulkPutUsage(allList, uidAtStart)));
      const daysToMark = rangeDays.filter((d) => d < todayStr);
      persistTask('已完成日期标记写入失败', () => (isStale() ? null : markDaysCompleted(uidAtStart, daysToMark, completedSet)));
    } else {
      const todayRange = getNDaysRange(1);
      const localKeys = new Set(Array.from(currentCache.keys()));
      const fetchedItems = await fetchPagedItems(todayRange.start, todayRange.end, pageSize, localKeys);
      if (isStale()) return [];
      lastEmptyTodayCheckAt = fetchedItems.length === 0 ? Date.now() : 0;
      fetchedItems.forEach(cacheItem);
      persistTask('IndexedDB 写入失败', () => (isStale() ? null : bulkPutUsage(fetchedItems, uidAtStart)));
    }

    return Array.from(currentCache.values());
  };

  /* ===================== Preact 运行时（@require 注入的全局，preact 10 仍提供 UMD） ===================== */

  /** preact.umd.js 挂全局 preact，hooks.umd.js 挂全局 preactHooks（preact 11 起仅 ESM，故锁定 10.x） */
  const { h, render, Fragment } = globalThis.preact;
  const { useState, useEffect, useLayoutEffect, useRef } = globalThis.preactHooks;
  /** htm 标签模板：免构建的 JSX 替代，内容自动转义（取代手写 escapeHtml） */
  const html = htm.bind(h);

  /** 细粒度订阅：仅当 store 指定顶层字段变化时重渲染本组件。 */
  const useStoreKeys = (store, ...keys) => {
    const [, force] = useState(0);
    const renderVals = keys.map((k) => store.state[k]);
    const lastRef = useRef(renderVals);
    lastRef.current = renderVals;
    useLayoutEffect(() => {
      const check = () => {
        const cur = keys.map((k) => store.state[k]);
        if (cur.every((v, i) => v === lastRef.current[i])) return;
        lastRef.current = cur;
        force((n) => n + 1);
      };
      const unsub = store.subscribe(check);
      /** 补偿检查：覆盖渲染到订阅建立之间漏掉的变更 */
      check();
      return unsub;
    }, [store, ...keys]);
  };

  /** 内联 SVG 图标（不依赖系统字体，跨平台渲染一致）；stroke 用 currentColor 继承按钮颜色 */
  const ICONS = {
    refresh: html`<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="23 4 23 10 17 10"/><polyline points="1 20 1 14 7 14"/><path d="M3.51 9a9 9 0 0 1 14.85-3.36L23 10M1 14l4.64 4.36A9 9 0 0 0 20.49 15"/></svg>`,
    close: html`<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>`,
    /** 日历图标（自定义日期范围条，替代 📅 emoji） */
    calendar: html`<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="4" width="18" height="18" rx="2" ry="2"/><line x1="16" y1="2" x2="16" y2="6"/><line x1="8" y1="2" x2="8" y2="6"/><line x1="3" y1="10" x2="21" y2="10"/></svg>`,
    /** 钥匙图标（登录状态已过期错误态，替代 🔑 emoji） */
    key: html`<svg width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 2l-2 2m-7.61 7.61a5.5 5.5 0 1 1-7.778 7.778 5.5 5.5 0 0 1 7.777-7.777zm0 0L15.5 7.5m0 0l3 3L22 7l-3-3m-3.5 3.5L19 4"/></svg>`,
    /** 锁图标（未登录错误态，替代 🔒 emoji） */
    lock: html`<svg width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="11" width="18" height="11" rx="2" ry="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/></svg>`,
    /** 错误图标（圆圈叉，加载失败错误态，替代 ❌ emoji） */
    error: html`<svg width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="10"/><line x1="15" y1="9" x2="9" y2="15"/><line x1="9" y1="9" x2="15" y2="15"/></svg>`,
  };

  /** 到期积分分桶的展示文案与悬浮说明，索引对应 ui.expiringCredits / consumeEntitlementData 的桶序 */
  const EXPIRING_BUCKETS = [
    { label: '24h内过期积分', cls: 'ttv-expiring-tag--critical', title: '未来 24 小时内将过期的剩余积分，过期后不可用' },
    { label: '24~48h过期积分', cls: 'ttv-expiring-tag--danger', title: '未来 24~48 小时内将过期的剩余积分，过期后不可用' },
    { label: '48~72h过期积分', cls: '', title: '未来 48~72 小时内将过期的剩余积分，过期后不可用' },
  ];

  /** 头部图标按钮 class（各弹窗操作按钮逐字一致，close 变体在使用处追加 ttv-close） */
  const ICON_BTN_CLS = 'ttv-icon-btn ttv-radius-5 flex items-center justify-center';

  /* ===================== 主弹窗组件 ===================== */

  /** 时间范围选择器（今天 / 7天 / 30天 / 自定义）；custom 模式展示日期条，点击打开日历弹窗 */
  const RangeSelector = () => {
    useStoreKeys(uiStore, 'currentRangeType', 'customDateStart', 'customDateEnd');
    const customText = ui.customDateStart && ui.customDateEnd ? ui.customDateStart + ' ~ ' + ui.customDateEnd : '选择日期范围';
    return html`
      <div class="ttv-range-selector flex items-center flex-wrap gap-2.5">
        <div class="ttv-range-buttons flex items-center gap-1">
          ${TIME_RANGE_OPTIONS.map((opt) => html`
            <button
              key=${opt.key}
              class=${'ttv-range-btn rounded py-1 px-3' + (opt.key === ui.currentRangeType ? ' ttv-range-active' : '')}
              onClick=${() => handleRangeClick(opt.key)}
            >${opt.shortLabel}</button>
          `)}
        </div>
        ${ui.currentRangeType === 'custom' && html`
          <div
            class="ttv-date-display rounded gap-1.5 ttv-p-4-10 ml-2"
            id="ttv-date-display"
            title="点击选择日期范围"
            onClick=${openDateRangePicker}
          >
            <span class="ttv-date-display-icon">${ICONS.calendar}</span>
            <span class="ttv-date-display-text">${customText}</span>
            <span class="ttv-date-display-arrow">▾</span>
          </div>
        `}
      </div>
    `;
  };

  /** 用户主动触发的重载（开弹窗 / 切范围 / 选日期）：强制核对身份，防止沿用上一账号的缓存 */
  const reloadFromFirstPage = () => reloadData(false, '加载数据失败', true);

  /** 处理时间范围切换；custom 无日期时先设默认近 7 天，再与其他范围一样请求数据 */
  const handleRangeClick = async (range) => {
    if (!range || range === ui.currentRangeType) return;
    ui.currentRangeType = range;

    if (range === 'custom' && (!ui.customDateStart || !ui.customDateEnd)) {
      const now = new Date();
      ui.customDateEnd = getDayKey(now);
      ui.customDateStart = getDayKey(new Date(now.getFullYear(), now.getMonth(), now.getDate() - 6));
    }

    await reloadFromFirstPage();
  };

  /** 主弹窗：头部（标题/范围选择/操作按钮）+ 内容区（加载/错误/数据） */
  const MainModal = () => {
    useStoreKeys(uiStore, 'loading', 'expiringCredits');
    useEffect(() => {
      const onKey = (e) => {
        if (e.key !== 'Escape') return;
        if (ui.pickerOpen) {
          ui.pickerOpen = false;
        } else {
          closeModal();
        }
      };
      document.addEventListener('keydown', onKey);
      return () => document.removeEventListener('keydown', onKey);
    }, []);

    const totalRows = tableRowsCache.length;

    return html`
      <div class="ttv-modal-overlay" id="ttv-modal">
        <div class="ttv-modal ttv-scrollbar ttv-radius-10">
          <div class="ttv-modal-header flex items-center gap-4 py-3 px-4 shrink-0">
            <div class="ttv-modal-title flex items-center gap-2.5 shrink-0">
              <span>用量明细</span>
              <span class="ttv-modal-sub">共 <b id="ttv-total-count">${totalRows}</b> 条记录</span>
            </div>
            <div class="ttv-range-selector-wrap flex items-center"><${RangeSelector} /></div>
            <div class="ttv-modal-actions flex items-center gap-1.5 shrink-0">
              ${ui.expiringCredits.map((credits, i) => credits > 0 && html`
                <span class="ttv-expiring-tag ${EXPIRING_BUCKETS[i].cls} ttv-radius-5" title="${EXPIRING_BUCKETS[i].title}">${EXPIRING_BUCKETS[i].label} ${formatNumber(credits)}</span>
              `)}
              <span class="ttv-version-tag">v${GM_info.script.version}</span>
              <button class=${ICON_BTN_CLS} title="刷新当前数据" onClick=${() => reloadData(true, '刷新数据失败')}>${ICONS.refresh}</button>
              <button class=${ICON_BTN_CLS + ' ttv-close'} title="关闭" onClick=${closeModal}>${ICONS.close}</button>
            </div>
          </div>
          <${ModalBody} />
        </div>
      </div>
    `;
  }

  /** 弹窗内容区：加载中 / 错误 / 数据（按模型统计 + 积分趋势） */
  const ModalBody = () => {
    useStoreKeys(uiStore, 'loading', 'error', 'authStale', 'idbUnavailable');
    if (ui.loading) return html`<${LoadingBody} />`;
    if (ui.error) return html`<${ErrorBody} err=${ui.error} />`;
    return html`
      <${Fragment}>
        ${ui.authStale && html`<div class="ttv-stale-tip py-2 px-5">未获取到登录凭据，当前为本地缓存数据，可能不是最新</div>`}
        ${ui.idbUnavailable && html`<div class="ttv-stale-tip py-2 px-5">本地缓存（IndexedDB）不可用，本次为实时拉取数据，刷新页面后需重新请求</div>`}
        <${GroupStats} />
        <${TrendSection} />
      <//>
    `;
  }

  const LoadingBody = () => {
    useStoreKeys(uiStore, 'currentRangeType', 'customDateStart', 'customDateEnd');
    const { label } = getCurrentTimeRange();
    return html`
      <div class="ttv-loading flex flex-col gap-3 justify-center ttv-p-80-20">
        <div class="ttv-spinner rounded-full"></div>
        <div>正在加载${label}数据...</div>
      </div>
    `;
  }

  /** 错误类型展示配置（唯一真相源）：按 err.name 查表得 图标/标题/操作提示。 */
  const ERROR_PRESENTATION = {
    AuthExpiredError: { icon: ICONS.key, title: '登录状态已过期', tip: 'Authorization 已过期，请在页面上触发一次请求后再次打开弹窗' },
    NotLoginError: { icon: ICONS.lock, title: '未登录', tip: '请先在 Trae 页面完成登录，再重新打开弹窗' },
    AuthMissingError: { icon: ICONS.error, title: '加载失败', tip: '请确认已在页面上操作加载过数据，以便获取 Authorization' },
  };

  /** 未登记错误类型的兜底展示 */
  const FALLBACK_ERROR_PRESENTATION = { icon: ICONS.error, title: '加载失败', tip: '请稍后重试，或检查网络连接' };

  /** 错误状态：按 err.name 查 ERROR_PRESENTATION，提示只展示一行 */
  const ErrorBody = ({ err }) => {
    const name = err instanceof Error ? err.name : '';
    const msg = err instanceof Error ? err.message : String(err);
    const pres = ERROR_PRESENTATION[name];
    const { icon, title } = pres || FALLBACK_ERROR_PRESENTATION;
    /** 单行提示文案：已登记错误用统一 tip，未登记错误用具体错误信息 */
    const detail = pres ? pres.tip : (msg || FALLBACK_ERROR_PRESENTATION.tip);
    return html`
      <div class="ttv-empty ttv-p-80-20">
        <div class="ttv-empty-icon flex items-center justify-center mb-3">${icon}</div>
        <div>${title}</div>
        <div class="ttv-empty-sub mt-2">${detail}</div>
      </div>
    `;
  }

  /* ===================== 日期范围选择器（日历） ===================== */

  const openDateRangePicker = () => {
    const confirmed = !!(ui.customDateStart && ui.customDateEnd);
    const base = confirmed ? new Date(ui.customDateStart + 'T00:00:00') : new Date();
    calendarState.year = base.getFullYear();
    calendarState.month = base.getMonth();
    calendarState.pickStart = confirmed ? ui.customDateStart : '';
    calendarState.pickEnd = confirmed ? ui.customDateEnd : '';
    ui.pickerOpen = true;
  }

  const closeDateRangePicker = () => {
    ui.pickerOpen = false;
  };

  const confirmDateRange = async () => {
    if (!calendarState.pickStart || !calendarState.pickEnd) return;
    ui.customDateStart = calendarState.pickStart;
    ui.customDateEnd = calendarState.pickEnd;
    closeDateRangePicker();
    await reloadFromFirstPage();
  };

  /** 月份前进/后退（跨年自动进位） */
  const shiftCalendarMonth = (delta) => {
    calendarState.month += delta;
    if (calendarState.month < 0) {
      calendarState.month = 11;
      calendarState.year--;
    }
    if (calendarState.month > 11) {
      calendarState.month = 0;
      calendarState.year++;
    }
  };

  /** 日历日期点击：无起点或已完整 → 开始新选择；早于起点 → 交换；否则设为终点 */
  const handleDateClick = (dateStr) => {
    const hasCompleteRange = calendarState.pickStart && calendarState.pickEnd;

    if (!calendarState.pickStart || hasCompleteRange) {
      calendarState.pickStart = dateStr;
      calendarState.pickEnd = '';
    } else if (dateStr <= calendarState.pickStart) {
      calendarState.pickEnd = calendarState.pickStart;
      calendarState.pickStart = dateStr;
    } else {
      calendarState.pickEnd = dateStr;
    }
  };

  /** 日历弹窗组件（position:fixed，挂载后定位到日期显示条下方） */
  const DateRangePicker = () => {
    useStoreKeys(calendarStore, 'year', 'month', 'pickStart', 'pickEnd');
    const pickerRef = useRef(null);

    const positionPicker = () => {
      const picker = pickerRef.current;
      const dateDisplay = document.getElementById('ttv-date-display');
      if (picker && dateDisplay) {
        const rect = dateDisplay.getBoundingClientRect();
        picker.style.position = 'fixed';
        picker.style.top = rect.bottom + 6 + 'px';
        picker.style.left = rect.left + 'px';
      }
    };

    useLayoutEffect(() => {
      positionPicker();
    });

    useEffect(() => {
      window.addEventListener('resize', positionPicker);
      const modal = document.querySelector('.ttv-modal');
      let observer = null;
      if (modal && typeof ResizeObserver !== 'undefined') {
        observer = new ResizeObserver(positionPicker);
        observer.observe(modal);
      }
      return () => {
        window.removeEventListener('resize', positionPicker);
        if (observer) observer.disconnect();
      };
    }, []);

    const { year, month } = calendarState;
    const firstDay = new Date(year, month, 1).getDay();
    const daysInMonth = new Date(year, month + 1, 0).getDate();
    const todayStr = getDayKey(new Date());

    const cells = [];
    for (let i = 0; i < firstDay; i++) {
      cells.push(html`<div key=${'e' + i} class="ttv-dp-cell ttv-dp-empty"></div>`);
    }
    for (let d = 1; d <= daysInMonth; d++) {
      const dateStr = getDayKey(new Date(year, month, d));
      const classes = ['ttv-dp-cell', 'rounded', 'ttv-dp-day'];
      if (dateStr === todayStr) classes.push('ttv-dp-today');
      if (dateStr === calendarState.pickStart) classes.push('ttv-dp-selected-start');
      if (dateStr === calendarState.pickEnd) classes.push('ttv-dp-selected-end');
      if (calendarState.pickStart && calendarState.pickEnd && dateStr > calendarState.pickStart && dateStr < calendarState.pickEnd) {
        classes.push('ttv-dp-in-range');
        classes.push('rounded-none');
      }
      cells.push(html`<div key=${dateStr} class=${classes.join(' ')} onClick=${() => handleDateClick(dateStr)}>${d}</div>`);
    }

    return html`
      <div ref=${pickerRef} class="ttv-daterange-picker rounded-[8px] p-3" id="ttv-daterange-picker">
        <div class="ttv-dp-header flex items-center ttv-p-0-2 mb-2">
          <button class="ttv-dp-nav rounded ttv-dp-prev flex items-center justify-center" title="上一月" onClick=${() => shiftCalendarMonth(-1)}>‹</button>
          <span class="ttv-dp-title">${year}年 ${month + 1}月</span>
          <button class="ttv-dp-nav rounded ttv-dp-next flex items-center justify-center" title="下一月" onClick=${() => shiftCalendarMonth(1)}>›</button>
        </div>
        <div class="ttv-dp-weekdays mb-1"><span class="py-1">日</span><span class="py-1">一</span><span class="py-1">二</span><span class="py-1">三</span><span class="py-1">四</span><span class="py-1">五</span><span class="py-1">六</span></div>
        <div class="ttv-dp-grid gap-0.5">${cells}</div>
        <div class="ttv-dp-footer flex items-center gap-2 ttv-pt-10 mt-2.5">
          <div class="ttv-dp-actions flex items-center gap-1.5 shrink-0">
            <button class="ttv-dp-btn rounded py-1 px-3 ttv-dp-cancel" onClick=${closeDateRangePicker}>取消</button>
            <button
              class="ttv-dp-btn rounded py-1 px-3 ttv-dp-confirm"
              disabled=${!(calendarState.pickStart && calendarState.pickEnd)}
              onClick=${confirmDateRange}
            >确定</button>
          </div>
        </div>
      </div>
    `;
  }

  /** 重载序号：用于丢弃过期请求的结果 */
  let reloadSeq = 0;

  /** 串行链：同一时刻只跑一个 fetchData，避免并发交错写坏 currentCache */
  let reloadChain = Promise.resolve();

  /**
   * 弹窗数据重载：loading 态 → fetchData → 重渲染 / 错误态。
   * @param {boolean} forceRefresh 强制全量拉取
   * @param {string} errorLabel 错误日志前缀
   * @param {boolean} [verifyIdentity] 是否强制核对登录身份，默认跟随 forceRefresh；自动刷新走节流校验
   */
  const reloadData = async (forceRefresh, errorLabel, verifyIdentity = forceRefresh) => {
    const seq = ++reloadSeq;
    ui.loading = true;
    ui.error = null;
    const task = reloadChain.then(async () => {
      if (seq !== reloadSeq) return;
      try {
        await fetchData(forceRefresh, verifyIdentity);
        if (seq !== reloadSeq) return;
        rebuildTableCache();
        ui.error = null;
      } catch (e) {
        if (seq === reloadSeq) {
          console.error('[Trae Token] ' + errorLabel, e);
          ui.error = /** @type {Error} */ (e);
        }
      } finally {
        if (seq === reloadSeq) ui.loading = false;
      }
    });
    reloadChain = task.catch(() => {});
    return task;
  }

  /** 打开弹窗（异步：主动调接口取数）；已打开时直接刷新数据 */
  const openModal = () => {
    if (ui.modalOpen) {
      reloadFromFirstPage();
      return;
    }

    ui.trendGranularity = 'day';
    ui.drillDownKey = '';
    ui.drillPage = 1;
    ui.modalOpen = true;
    reloadFromFirstPage();
  };

  /** 自动刷新冷却（毫秒）：合并短时间连续触发的 visibilitychange，冷却从刷新「完成」时刻起算 */
  const AUTO_REFRESH_COOLDOWN = 3000;

  /** 上次自动刷新完成的时间戳 */
  let lastAutoRefreshTime = 0;

  /** 自动刷新进行中标志：切回事件只跳过、不排队，避免长耗时刷新被后续 visibilitychange 不断叠加 */
  let autoRefreshInFlight = false;

  /** 切回页面时自动刷新：弹窗打开时按增量策略刷新数据；进行中 / 冷却期内直接跳过（身份校验走 60s 节流） */
  const autoRefreshOnReturn = () => {
    if (!ui.modalOpen) return;
    if (autoRefreshInFlight || ui.loading) return;
    const now = Date.now();
    if (now - lastAutoRefreshTime < AUTO_REFRESH_COOLDOWN) return;
    if (lastEmptyTodayCheckAt && now - lastEmptyTodayCheckAt < EMPTY_TODAY_COOLDOWN) return;
    autoRefreshInFlight = true;
    lastAutoRefreshTime = now;
    reloadData(false, '加载数据失败')
      .catch(() => {})
      .finally(() => {
        lastAutoRefreshTime = Date.now();
        autoRefreshInFlight = false;
      });
  }

  /** 上次观测到的可见性状态：过滤「状态未变化」的重复 visibilitychange（部分浏览器/扩展会连发） */
  let lastVisibilityState = document.visibilityState;

  document.addEventListener('visibilitychange', () => {
    const state = document.visibilityState;
    if (state === lastVisibilityState) return;
    lastVisibilityState = state;
    if (state !== 'visible') return;
    autoRefreshOnReturn();
  });

  /** 关闭弹窗（所有弹窗由 Preact 统一卸载），并重置趋势状态、释放行数据引用与相关缓存 */
  const closeModal = () => {
    ui.modalOpen = false;
    ui.pickerOpen = false;
    ui.drillDownKey = '';
    ui.drillPage = 1;
    ui.chartRows = null;
    trendSeriesMemo.reset();
    getTrendChartSvg.reset();
    getDrillRows.reset();
  }

  /* ===================== 行数据转换与趋势渲染 ===================== */

  /** 把 UsageItem 转为行数据 @param {UsageItem} item */
  const toRow = (item) => {
    /** 产品端标签（同一会话主行与明细行共用，只计算一次） */
    const product = getProductLabel(item.usage_source);
    const isAutoMode = typeof item.mode === 'string' && item.mode.toLowerCase() === 'auto';
    const groupDetails = Array.isArray(item.usage_group_details) ? item.usage_group_details : [];
    /** 明细行数组：仅当分组明细多于 1 条时生成，否则为 null（表格按单行渲染主行汇总） */
    const details = groupDetails.length > 1
      ? groupDetails.map((d) => ({
          model: d.model_display_name || d.group_key || '-',
          product,
          credits: d.credits_float || 0,
          cost: d.cost_money_float || 0,
          /** 沿用主行会话的 max 模式标记 */
          useMaxMode: !!item.use_max_mode,
        }))
      : null;
    return {
      session_id: item.session_id,
      usage_time: item.usage_time || 0,
      previewFull: item.user_input_preview || '',
      model: item.model_name || (isAutoMode ? 'Auto' : '-'),
      product,
      credits: item.credits_float || 0,
      cost: item.cost_money_float || 0,
      /** 是否使用 max 模式（用于在模型名后展示 max 标记） */
      useMaxMode: !!item.use_max_mode,
      /** 分组明细行（usage_group_details 转换后），多条时表格拆多行渲染 */
      details,
    };
  }

  /** 单次遍历聚合（合计统计 + 按模型分组一步完成）：多明细行按明细分别累加（与表格拆行口径一致）。 */
  const aggregateRows = (rows) => {
    /** 合计统计（SUM_FIELDS 逐字段累加，与表格拆行口径一致） */
    const sum = zeroSum();
    /** @type {Map<string, {credits:number, cost:number, count:number}>} */
    const map = new Map();
    for (const r of rows) {
      for (const line of linesOf(r)) {
        for (const f of SUM_FIELDS) sum[f] += line[f];
        const groupKey = String(line.model || '-');
        const cur = map.get(groupKey) || {
          model: groupKey,
          ...zeroSum(),
          count: 0,
        };
        for (const f of SUM_FIELDS) cur[f] += line[f];
        cur.count += 1;
        map.set(groupKey, cur);
      }
    }
    return { sum, groups: Array.from(map.values()).sort((a, b) => b.credits - a.credits) };
  }

  /** 生成页码节点列表（最多 7 个，首尾固定，中间省略号折叠） */
  const pageNumbers = (current, total, onJump) => {
    /** @param {number} p 页码 */
    const pageNumBtn = (p) => html`
      <button
        key=${p}
        class=${'ttv-page-num rounded px-2' + (p === current ? ' ttv-page-active' : '')}
        onClick=${() => onJump(p)}
      >${p}</button>
    `;

    if (total <= 7) return Array.from({ length: total }, (_, i) => pageNumBtn(i + 1));

    /** @type {(number|string)[]} */
    const pages = [1];
    if (current > 4) pages.push('...');
    const start = Math.max(2, current - 2);
    const end = Math.min(total - 1, current + 2);
    for (let i = start; i <= end; i++) pages.push(i);
    if (current < total - 3) pages.push('...');
    pages.push(total);

    return pages.map((p, idx) =>
      p === '...'
        ? html`<span key=${'e' + idx} class="ttv-page-ellipsis px-1">...</span>`
        : pageNumBtn(/** @type {number} */ (p))
    );
  }

  /** 翻页控件（上一页 / 页码 / 下一页）：趋势下钻分页使用 */
  const Pager = ({ current, totalPages, onJump }) => html`
    <${Fragment}>
      <button class="ttv-page-btn rounded px-2" disabled=${current === 1} onClick=${() => onJump(current - 1)}>上一页</button>
      ${pageNumbers(current, totalPages, onJump)}
      <button class="ttv-page-btn rounded px-2" disabled=${current === totalPages} onClick=${() => onJump(current + 1)}>下一页</button>
    <//>
  `;

  /** 按当前维度(日/周/月)聚合积分序列（纯计算）：返回覆盖整个范围的连续桶（无记录桶补 0） */
  const buildTrendSeries = (rows) => {
    const { start, end } = getCurrentTimeRange();
    const startD = new Date(start * 1000);
    const endD = new Date(end * 1000);

    /** @type {{key: string, label: string, startTs: number, endTs: number, credits: number, rowCount: number}[]} */
    const buckets = [];
    /** 追加一个空桶（起止 Date → 秒级时间戳） */
    const pushBucket = (s, e, key, label) => buckets.push({
      key,
      label,
      startTs: Math.floor(s.getTime() / 1000),
      endTs: Math.floor(e.getTime() / 1000),
      credits: 0,
      rowCount: 0,
    });

    if (ui.trendGranularity === 'week') {
      for (let ws = getWeekStart(startD); ws.getTime() <= endD.getTime(); ws.setDate(ws.getDate() + 7)) {
        const we = new Date(ws);
        we.setDate(we.getDate() + 6);
        we.setHours(23, 59, 59, 999);
        const key = getDayKey(ws);
        pushBucket(ws, we, key, key.slice(5) + '~' + getDayKey(we).slice(5));
      }
    } else if (ui.trendGranularity === 'month') {
      for (let m = new Date(startD.getFullYear(), startD.getMonth(), 1); m <= endD; m.setMonth(m.getMonth() + 1)) {
        const last = new Date(m.getFullYear(), m.getMonth() + 1, 0, 23, 59, 59, 999);
        const label = `${m.getFullYear()}-${pad2(m.getMonth() + 1)}`;
        pushBucket(m, last, label, label);
      }
    } else {
      for (let d = new Date(startD); d.getTime() <= endD.getTime(); d.setDate(d.getDate() + 1)) {
        const next = new Date(d);
        next.setHours(23, 59, 59, 999);
        const key = getDayKey(d);
        pushBucket(d, next, key, key.slice(5));
      }
    }

    for (const r of rows) {
      if (!r.usage_time) continue;
      let lo = 0;
      let hi = buckets.length - 1;
      let idx = -1;
      while (lo <= hi) {
        const mid = (lo + hi) >> 1;
        if (buckets[mid].startTs <= r.usage_time) {
          idx = mid;
          lo = mid + 1;
        } else {
          hi = mid - 1;
        }
      }
      const bucket = idx >= 0 ? buckets[idx] : null;
      if (bucket && r.usage_time <= bucket.endTs) {
        bucket.credits += r.credits;
        bucket.rowCount += 1;
      }
    }

    return { buckets, count: buckets.length };
  }

  /** 趋势序列（按 rows 引用 / 聚合维度 / 时间范围记忆化） */
  const trendSeriesMemo = memoLast((rows) => buildTrendSeries(rows));

  const getTrendSeries = (rows) => {
    const { start, end } = getCurrentTimeRange();
    return trendSeriesMemo(rows, ui.trendGranularity, start, end);
  };

  /** 指定下钻桶的明细行（区间内按时间倒序，按桶对象引用记忆化） */
  const getDrillRows = memoLast((rows, bucket) => rows
    .filter((r) => r.usage_time >= bucket.startTs && r.usage_time <= bucket.endTs)
    .sort((a, b) => b.usage_time - a.usage_time));

  /** 构建积分趋势柱状图 SVG（纯 SVG 无依赖，悬浮经 <title> 显示桶内积分） */
  const buildTrendChartSvg = (rows) => {
    const data = getTrendSeries(rows);
    if (!data || data.count === 0) return '';
    const { buckets } = data;
    const count = buckets.length;

    const W = 1400;
    const H = ui.drillDownKey ? 180 : 280;
    const padLeft = 56;
    const padRight = 28;
    const padTop = 30;
    const padBottom = 32;
    const max = buckets.reduce((m, d) => Math.max(m, d.credits), 0);
    const niceMax = max > 0 ? niceAxisMax(max) : 1;
    const plotW = W - padLeft - padRight;
    const plotH = H - padTop - padBottom;
    const slotW = plotW / count;
    const gap = Math.min(12, slotW * 0.2);
    const barW = Math.max(1, Math.min(slotW - gap * 2, 80));
    const barRx = Math.min(3, barW / 2);
    const labelStep = count <= 31 ? 1 : Math.ceil(count / 31);
    /** @type {number[]} 抽稀后的桶下标（自 0 按步长取样，天然升序，无需排序） */
    const labelIdx = [];
    for (let i = 0; i < count; i += labelStep) labelIdx.push(i);
    if (labelIdx[labelIdx.length - 1] !== count - 1) labelIdx.push(count - 1);
    const bars = buckets.map((d, i) => {
      const h = (d.credits / niceMax) * plotH;
      return {
        ...d,
        cx: padLeft + i * slotW + slotW / 2,
        x: padLeft + i * slotW + (slotW - barW) / 2,
        y: padTop + plotH - h,
        h,
      };
    });

    /** 每个桶渲染为一组：可见柱子 + 贯穿绘图区全高的透明热区 rect（窄柱/矮柱也能轻松点中），悬浮提示挂在组上 */
    const rectStr = bars
      .map(
        (b) =>
          `<g class="ttv-trend-group" data-key="${b.key}" style="cursor:pointer"><title>${b.key}：${b.rowCount > 0 ? formatNumber(b.credits) + ' 积分（点击查看明细）' : '无记录'}</title><rect class="ttv-trend-bar" x="${b.x.toFixed(1)}" y="${b.y.toFixed(1)}" width="${barW.toFixed(1)}" height="${Math.max(b.h, 1).toFixed(1)}" rx="${barRx.toFixed(1)}" fill="${b.key === ui.drillDownKey ? 'var(--bg-bg-brand, #32f08c)' : 'color-mix(in srgb, var(--bg-bg-brand, #32f08c) 70%, transparent)'}"/><rect class="ttv-trend-hit" data-key="${b.key}" x="${(b.cx - slotW / 2).toFixed(1)}" y="${padTop}" width="${slotW.toFixed(1)}" height="${plotH.toFixed(1)}" fill="transparent"/></g>`
      )
      .join('');
    const labels = labelIdx
      .map((i) => {
        const b = bars[i];
        return `<text x="${b.cx.toFixed(1)}" y="${Math.max(12, b.y - 7).toFixed(1)}" text-anchor="middle" font-size="12" font-weight="600" fill="var(--bg-bg-brand, #32f08c)">${formatNumber(Math.round(b.credits))}</text>`;
      })
      .join('');

    const yTicks = [1, 0.75, 0.5, 0.25, 0].map((f) => ({
      v: niceMax * f,
      y: padTop + (1 - f) * plotH,
    }));
    const yAxis = yTicks
      .map(
        (t) => `
          <line x1="${padLeft}" y1="${t.y.toFixed(1)}" x2="${W - padRight}" y2="${t.y.toFixed(1)}" stroke="rgba(255,255,255,0.08)" stroke-width="1"/>
          <text x="${padLeft - 8}" y="${(t.y + 3.5).toFixed(1)}" text-anchor="end" font-size="12" fill="var(--text-text-secondary, #a6aab5)">${formatNumber(t.v)}</text>
        `
      )
      .join('');
    const yAxisLine = `<line x1="${padLeft}" y1="${padTop}" x2="${padLeft}" y2="${padTop + plotH}" stroke="rgba(255,255,255,0.15)" stroke-width="1"/>`;

    const xAxis = labelIdx
      .map(
        (i) =>
          `<text x="${bars[i].cx.toFixed(1)}" y="${H - 10}" text-anchor="middle" font-size="12" fill="var(--text-text-secondary, #a6aab5)">${bars[i].label}</text>`
      )
      .join('');

    return `
      <svg viewBox="0 0 ${W} ${H}" preserveAspectRatio="xMidYMid meet" aria-hidden="true">
        ${yAxis}
        ${yAxisLine}
        ${rectStr}
        ${labels}
        ${xAxis}
      </svg>
    `;
  }

  /** 主弹窗内嵌积分趋势区（替代原独立趋势弹窗与主表格）：维度切换 + SVG 柱状图 + 下钻明细 */
  const TrendSection = () => {
    useStoreKeys(uiStore, 'loading', 'chartRows', 'trendGranularity', 'drillDownKey');
    const svg = getTrendChartSvg(ui.chartRows, ui.trendGranularity, ui.drillDownKey);

    /** 柱状图点击（事件委托）：命中柱子切换下钻桶，其余点击忽略 */
    const handleChartClick = (e) => {
      const rect = e.target && typeof e.target.closest === 'function' ? e.target.closest('rect[data-key]') : null;
      if (!rect) return;
      const key = rect.getAttribute('data-key') || '';
      if (ui.drillDownKey !== key) {
        const bucket = getTrendSeries(ui.chartRows || []).buckets.find((b) => b.key === key);
        if (!bucket || bucket.rowCount === 0) return;
      }
      ui.drillPage = 1;
      ui.drillDownKey = ui.drillDownKey === key ? '' : key;
    };

    return html`
      <div class="ttv-model-wrap px-5 mb-3">
        <div class="ttv-section-title pl-2 mt-4 mb-2 flex items-center justify-between">
          <span>积分趋势</span>
          <div class="ttv-trend-toggle flex items-center gap-1">
            ${[['day', '日'], ['week', '周'], ['month', '月']].map(([g, label]) => html`
              <button
                key=${g}
                class=${'ttv-trend-btn rounded py-1 px-3' + (g === ui.trendGranularity ? ' ttv-trend-active' : '')}
                onClick=${() => {
                  if (g !== ui.trendGranularity) {
                    ui.trendGranularity = /** @type {TrendGranularity} */ (g);
                    ui.drillDownKey = '';
                  }
                }}
              >${label}</button>
            `)}
          </div>
        </div>
        <div class="ttv-chart-modal-body py-2" dangerouslySetInnerHTML=${{ __html: svg }} onClick=${handleChartClick}></div>
        <${ChartDrillDown} />
      </div>
    `;
  }

  /** 趋势图 SVG（按 chartRows 引用 / 聚合维度 / 下钻 key 记忆化） */
  const getTrendChartSvg = memoLast((rows) => buildTrendChartSvg(rows || []));

  /** 下钻明细区：选中桶内的记录按时间倒序分页（区间复用 getTrendSeries 的 startTs/endTs，与柱子同口径） */
  const ChartDrillDown = () => {
    useStoreKeys(uiStore, 'chartRows', 'drillDownKey', 'drillPage', 'trendGranularity');
    const drillScrollRef = useRef(null);

    useEffect(() => {
      if (drillScrollRef.current) drillScrollRef.current.scrollTop = 0;
    }, [ui.drillDownKey, ui.drillPage]);

    if (!ui.drillDownKey || !ui.chartRows) return null;
    const bucket = getTrendSeries(ui.chartRows).buckets.find((b) => b.key === ui.drillDownKey);
    if (!bucket) return null;
    const rows = getDrillRows(ui.chartRows, bucket);
    if (rows.length === 0) return null;
    const totalPages = Math.max(1, Math.ceil(rows.length / DRILL_PAGE_SIZE));
    const current = Math.min(ui.drillPage, totalPages);
    const startIdx = (current - 1) * DRILL_PAGE_SIZE;
    const shown = rows.slice(startIdx, startIdx + DRILL_PAGE_SIZE);

    /** 下钻翻页（页码/上一页/下一页，越界自动忽略）；滚动复位由上方 useEffect 监听 ui.drillPage 变化处理 */
    const handleDrillPageJump = (target) => {
      if (target >= 1 && target <= totalPages && target !== current) {
        ui.drillPage = target;
      }
    };

    return html`
      <div class="ttv-drill px-5 flex flex-col gap-2">
        <div class="ttv-section-title pl-2">
          ${bucket.label} 明细
          <span class="ttv-drill-total ml-2">
            <span class="ttv-metric">
              <span class="ttv-metric-label">记录数</span>
              <span class="ttv-metric-value">${formatNumber(rows.length)}</span>
            </span>
            <span class="ttv-metric-divider" aria-hidden="true"></span>
            <span class="ttv-sr-only">，</span>
            <span class="ttv-metric">
              <span class="ttv-metric-label">积分</span>
              <span class="ttv-metric-value">${formatNumber(bucket.credits)}</span>
            </span>
          </span>
        </div>
        <div ref=${drillScrollRef} class="ttv-drill-scroll ttv-scrollbar rounded-[6px]">
          <div class="ttv-grid-head">
            <div class="ttv-hcell ttv-p-6-10">时间</div>
            <div class="ttv-hcell ttv-p-6-10">使用记录</div>
            <div class="ttv-hcell ttv-p-6-10">模型</div>
            <div class="ttv-hcell ttv-p-6-10">产品端</div>
            <div class="ttv-hcell ttv-p-6-10">积分/金额</div>
          </div>
          ${shown.map((r) => html`
            <div key=${r.session_id} class="ttv-grid-row">
              <div class="ttv-cell ttv-p-6-10 ttv-time"><${TimeCell} ts=${r.usage_time} /></div>
              <div class="ttv-cell ttv-p-6-10 ttv-preview" title=${previewText(r)}>${previewText(r)}</div>
              <div class="ttv-cell ttv-p-6-10 ttv-center ttv-model-cell">${modelCellInner(r)}</div>
              <div class="ttv-cell ttv-p-6-10 ttv-center">${r.product}</div>
              <div class="ttv-cell ttv-p-6-10 ttv-creditcost">${creditCostInner(r)}</div>
            </div>
          `)}
        </div>
        ${totalPages > 1 && html`
          <div class="ttv-drill-pager flex items-center justify-center gap-1.5 pl-2">
            <${Pager} current=${current} totalPages=${totalPages} onJump=${handleDrillPageJump} />
            <span class="ml-2">第 ${current} / ${totalPages} 页</span>
          </div>
        `}
      </div>
    `;
  };

  /** 重建表格数据缓存（reloadData 拿到新数据后调用，唯一重建点）：行转换 + 排序 + 汇总统计 + 分组。 */
  const rebuildTableCache = () => {
    tableRowsCache = Array.from(currentCache.values())
      .map(toRow)
      .sort((a, b) => b.usage_time - a.usage_time);

    const { sum, groups } = aggregateRows(tableRowsCache);
    tableSumCache = sum;
    tableModelGroupsCache = groups;
    ui.chartRows = tableRowsCache;
  }

  /* ===================== 占比条（按模型统计） ===================== */

  /** 已登记固定色（Auto 专属色） */
  const REGISTERED_COLORS = new Set([AUTO_COLOR]);

  /** 给分组数组附加积分占比（sharePct / shareColor），按分组数组引用记忆化 */
  const withShare = memoLast((groups) => {
    const total = groups.reduce((s, g) => s + g.credits, 0);

    /** 已占用色预登记全部登记色，兜底哈希只取未被预留的色板色 */
    const taken = new Set(REGISTERED_COLORS);

    const colorOf = new Map();
    for (const g of groups) {
      const name = g.model;
      if (colorOf.has(name)) continue;
      if (name === 'Auto') {
        colorOf.set(name, AUTO_COLOR);
        continue;
      }
      let h = 0;
      for (let i = 0; i < name.length; i++) h = (h * 31 + name.charCodeAt(i)) | 0;
      let idx = Math.abs(h) % SHARE_PALETTE.length;
      for (let n = 0; n < SHARE_PALETTE.length && taken.has(SHARE_PALETTE[idx]); n++) {
        idx = (idx + 1) % SHARE_PALETTE.length;
      }
      const color = SHARE_PALETTE[idx];
      colorOf.set(name, color);
      taken.add(color);
    }

    return groups.map((g) => ({
      ...g,
      sharePct: total > 0 ? (g.credits / total) * 100 : 0,
      shareColor: colorOf.get(g.model),
    }));
  });

  /** 顶部堆叠占比条：分段宽度按积分占比分配，悬浮显示组名 / 积分 / 占比 */
  const ShareBar = ({ marked }) => {
    if (!marked.length) return null;
    return html`
      <div class="ttv-share-bar">
        ${marked.map((g) => g.sharePct > 0 && html`
          <div
            key=${g.model}
            class="ttv-share-seg"
            style=${{ width: g.sharePct + '%', background: g.shareColor }}
            title=${`${g.model}：${formatNumber(g.credits)} 积分（${g.sharePct.toFixed(1)}%）`}
          ></div>
        `)}
      </div>
    `;
  }

  /** 行内占比单元格：迷你横条 + 百分比文本（与顶部占比条同色） */
  const ShareCell = ({ g }) => html`
    <div class="ttv-cell ttv-p-6-10 ttv-share-cell">
      <div class="ttv-share-mini"><div style=${{ width: Math.min(100, g.sharePct) + '%', background: g.shareColor }}></div></div>
      <span class="ttv-share-text">${g.sharePct > 0 ? g.sharePct.toFixed(1) + '%' : '—'}</span>
    </div>
  `;

  /** 分组统计卡片（按模型统计），数据源变化时才重算缓存 */
  const GroupStats = () => {
    const modelGroups = tableModelGroupsCache;
    if (modelGroups.length === 0) return null;

    /** 分组数据（附带占比信息，顶部占比条与行内迷你条同色） */
    const groups = withShare(modelGroups);

    return html`
      <div class="ttv-model-wrap px-5 mb-3">
        <div class="ttv-section-title pl-2 mt-4 mb-2">
          <span>按模型统计</span>
          <span class="ttv-summary-inline ml-2">
            <span class="ttv-metric">
              <span class="ttv-metric-label">总积分</span>
              <span class="ttv-metric-value">${formatNumber(tableSumCache.credits)}</span>
            </span>
            <span class="ttv-metric-divider" aria-hidden="true"></span>
            <span class="ttv-sr-only">，</span>
            <span class="ttv-metric">
              <span class="ttv-metric-label">总金额</span>
              <span class="ttv-metric-value">￥${formatNumber(tableSumCache.cost)}</span>
            </span>
          </span>
        </div>
        <${ShareBar} marked=${groups} />
        <div class="ttv-model-scroll ttv-scrollbar">
          <div class="ttv-grid-head">
            <div class="ttv-hcell ttv-p-8-10">模型</div>
            <div class="ttv-hcell ttv-p-8-10">记录数</div>
            <div class="ttv-hcell ttv-p-8-10">积分/金额</div>
            <div class="ttv-hcell ttv-p-8-10">占比<span class="ttv-coef-help-icon rounded-full ml-1" title="该模型积分消耗占所选时间段总积分的比例">?</span></div>
          </div>
          ${groups.map((g) => html`
            <div key=${g.model} class="ttv-grid-row">
              <div class="ttv-cell ttv-p-6-10 ttv-center">${g.model}</div>
              <div class="ttv-cell ttv-p-6-10 ttv-center ttv-num">${formatNumber(g.count)}</div>
              <div class="ttv-cell ttv-p-6-10 ttv-creditcost">${creditCostInner(g)}</div>
              <${ShareCell} g=${g} />
            </div>
          `)}
        </div>
      </div>
    `;
  }

  const TimeCell = ({ ts }) => {
    const s = formatDateTime(ts);
    if (!s) return html`<div>-</div>`;
    return html`
      <${Fragment}>
        <div class="ttv-time-date">${s.slice(0, 10)}</div>
        <div class="ttv-time-time">${s.slice(11)}</div>
      <//>
    `;
  }

  /** 积分/金额上下结构内容（表体与「按模型统计」共用）：积分在上，￥金额在下 */
  const creditCostInner = (line) =>
    html`<div class="ttv-creditcost-credits">${formatNumber(line.credits)}</div><div class="ttv-creditcost-cost">￥${formatNumber(line.cost)}</div>`;

  /** 模型单元格内容（下钻明细共用）：模型名 + Max 标记 */
  const modelCellInner = (line) => html`
    ${String(line.model ?? '')}${line.useMaxMode && html`<span class="ttv-max-tag rounded-[3px] ttv-p-1-6 ml-[6px]" title="Max 模式">Max</span>`}
  `;

  /* ===================== Preact 根组件挂载 ===================== */

  /** 根组件：常驻挂载，弹窗开关由 ui.modalOpen 驱动；各组件经 useStoreKeys 按字段订阅。 */
  const App = () => {
    useStoreKeys(uiStore, 'modalOpen', 'loading', 'pickerOpen');

    if (!ui.modalOpen) return null;

    return html`
      <${Fragment}>
        <${MainModal} />
        ${ui.pickerOpen && html`<${DateRangePicker} />`}
      <//>
    `;
  }

  /** 常驻根容器：所有弹窗由 Preact 统一挂载/卸载 */
  const rootContainer = document.createElement('div');
  rootContainer.id = 'ttv-root';
  document.body.appendChild(rootContainer);
  render(html`<${App} />`, rootContainer);

  /* ===================== DOM 监听 & 启动 ===================== */

  /** 简易节流：mutation 风暴期间每 250ms 至多尝试一次注入（按钮已存在时 injectButton 直接返回，开销可忽略） */
  let injectScheduled = false;
  const scheduleInjectCheck = () => {
    if (injectScheduled) return;
    injectScheduled = true;
    setTimeout(() => {
      injectScheduled = false;
      injectButton();
    }, 250);
  };

  /** 常驻结构监听：按钮被 SPA 重渲染移除后随 mutation 自动重注（只观察 childList，避免样式变更触发） */
  new MutationObserver(scheduleInjectCheck).observe(document.body, { childList: true, subtree: true });

  /** 监听 SPA 路由变化：包装 pushState/replaceState（SPA 复用 DOM 节点时 childList 不变），路由变化时补一次注入检查 */
  (function patchHistory() {
    /** @type {string} 当前 URL，路由变化时用于对比 */
    let lastUrl = location.href;
    const onRouteChange = () => {
      if (location.href === lastUrl) return;
      lastUrl = location.href;
      scheduleInjectCheck();
    };
    const origPush = history.pushState;
    const origReplace = history.replaceState;
    history.pushState = function () {
      const ret = origPush.apply(this, arguments);
      onRouteChange();
      return ret;
    };
    history.replaceState = function () {
      const ret = origReplace.apply(this, arguments);
      onRouteChange();
      return ret;
    };
    window.addEventListener('popstate', onRouteChange);
  })();

  setTimeout(injectButton, 800);

  /* ===================== 样式 ===================== */

  /** GM_addStyle 的等价实现（@grant none 下无法使用 GM API）：创建 <style> 节点插入文档头 */
  const style = document.createElement('style');
  style.textContent = `
    .ttv-p-4-10 { padding: 4px 10px; }
    .ttv-p-80-20 { padding: 80px 20px; }
    .ttv-p-0-2 { padding: 0 2px; }
    .ttv-p-1-6 { padding: 1px 6px; }
    .ttv-p-6-10 { padding: 6px 10px; }
    .ttv-p-8-10 { padding: 8px 10px; }
    .ttv-pt-10 { padding-top: 10px; }
    .ttv-radius-5 { border-radius: 5px; }
    .ttv-radius-10 { border-radius: 10px; }

    .ttv-btn { display: block; background: transparent; color: var(--bg-bg-brand, #32f08c); border: 1px solid var(--bg-bg-brand, #32f08c); font-size: 13px; cursor: pointer; vertical-align: middle; }
    .ttv-btn:hover { background: color-mix(in srgb, var(--bg-bg-brand, #32f08c) 10%, transparent); }

    .ttv-modal-overlay { position: fixed; inset: 0; background: rgba(0, 0, 0, 0.65); display: flex; align-items: center; justify-content: center; z-index: 999999; animation: ttv-fade-in 0.18s ease-out; }
    @keyframes ttv-fade-in { from { opacity: 0; } to { opacity: 1; } }

    .ttv-modal { width: 90vw; max-width: 1200px; max-height: 86vh; background: var(--bg-bg-base-secondary, #121314); color: var(--text-text-default, #f5f9fe); box-shadow: 0 20px 60px rgba(0, 0, 0, 0.6); display: flex; flex-direction: column; overflow: auto; animation: ttv-zoom-in 0.18s ease-out; }
    @keyframes ttv-zoom-in { from { transform: scale(0.96); opacity: 0; } to { transform: scale(1); opacity: 1; } }

    .ttv-modal-header { position: sticky; top: 0; border-bottom: 1px solid var(--bg-bg-overlay-l3, #edeff221); background: var(--bg-bg-base-tertiary, #2a2d31); }
    .ttv-modal-title, .ttv-dp-title { font-size: 14px; font-weight: 600; color: var(--text-text-default-hover, var(--text-text-default, #f5f9fe)); }
    .ttv-modal-title { align-items: baseline; }
    .ttv-modal-sub { font-size: 12px; color: var(--text-text-secondary, #a6aab5); }
    .ttv-modal-sub b { color: var(--bg-bg-brand, #32f08c); font-weight: 600; }
    .ttv-version-tag { font-size: 11px; line-height: 1; color: var(--text-text-secondary, #a6aab5); user-select: none; }
    .ttv-expiring-tag { font-size: 11px; line-height: 1; color: #ffb020; background: #ffb0201a; border: 1px solid #ffb02059; padding: 4px 6px; white-space: nowrap; user-select: none; }
    .ttv-expiring-tag--danger { color: #ff7a45; background: #ff7a451a; border-color: #ff7a4559; }
    .ttv-expiring-tag--critical { color: #ff4d4f; background: #ff4d4f1a; border-color: #ff4d4f59; }
    .ttv-icon-btn, .ttv-dp-nav { background: transparent; border: 1px solid var(--border-border-neutral-l2, #ffffff1f); cursor: pointer; transition: all 0.15s; line-height: 1; }
    .ttv-icon-btn { width: 28px; height: 28px; color: var(--text-text-default, #f5f9fe); font-size: 14px; }
    .ttv-icon-btn svg { display: block; flex-shrink: 0; }
    .ttv-dp-nav { width: 26px; height: 26px; color: var(--text-text-secondary, #a6aab5); font-size: 16px; }
    .ttv-icon-btn:hover, .ttv-dp-nav:hover, .ttv-range-btn:hover, .ttv-trend-btn:hover { background: var(--bg-bg-overlay-l4, #edeff22e); color: var(--text-text-default-hover, var(--text-text-default, #f5f9fe)); border-color: var(--border-border-neutral-l3, #ffffff2e); }
    .ttv-icon-btn.ttv-close:hover { background: var(--status-error-default, #f64d46); border-color: var(--status-error-default, #f64d46); }

    .ttv-range-selector-wrap { flex: 1; justify-content: center; min-width: 0; }
    .ttv-range-btn.ttv-range-active, .ttv-trend-btn.ttv-trend-active { background: var(--bg-bg-brand, #32f08c); color: var(--bg-bg-base-secondary, #121314); border-color: var(--bg-bg-brand, #32f08c); font-weight: 600; }
    .ttv-range-btn.ttv-range-active:hover, .ttv-trend-btn.ttv-trend-active:hover { background: var(--bg-bg-brand-hover, #0fdc78); border-color: var(--bg-bg-brand-hover, #0fdc78); }
    .ttv-date-display { display: inline-flex; align-items: center; background: var(--bg-bg-overlay-l2, #edeff214); color: var(--text-text-default, #f5f9fe); border: 1px solid var(--border-border-neutral-l2, #ffffff1f); font-size: 12px; cursor: pointer; transition: all 0.15s; white-space: nowrap; }
    .ttv-date-display:hover { border-color: var(--bg-bg-brand, #32f08c); color: var(--text-text-default-hover, var(--text-text-default, #f5f9fe)); background: var(--bg-bg-overlay-l4, #edeff22e); }
    .ttv-date-display-icon { font-size: 14px; line-height: 1; }
    .ttv-date-display-arrow { font-size: 10px; color: var(--text-text-secondary, #a6aab5); }

    .ttv-daterange-picker { position: fixed; z-index: 1000001; background: var(--bg-bg-base-secondary, #121314); color: var(--text-text-default, #f5f9fe); border: 1px solid var(--border-border-neutral-l2, #ffffff1f); box-shadow: 0 8px 30px rgba(0, 0, 0, 0.5); width: 260px; box-sizing: border-box; animation: ttv-dp-fade-in 0.15s ease-out; }
    @keyframes ttv-dp-fade-in { from { opacity: 0; transform: translateY(-4px); } to { opacity: 1; transform: translateY(0); } }

    .ttv-dp-header { justify-content: space-between; }
    .ttv-dp-weekdays, .ttv-dp-grid { display: grid; grid-template-columns: repeat(7, 1fr); }
    .ttv-dp-weekdays span { text-align: center; font-size: 11px; color: var(--text-text-secondary, #a6aab5); }
    .ttv-dp-cell { height: 30px; display: flex; align-items: center; justify-content: center; font-size: 12px; cursor: pointer; transition: all 0.12s; user-select: none; }
    .ttv-dp-cell.ttv-dp-empty { cursor: default; visibility: hidden; }
    .ttv-dp-cell.ttv-dp-day:hover { background: var(--border-border-neutral-l2, #ffffff1f); color: var(--text-text-default-hover, var(--text-text-default, #f5f9fe)); }
    .ttv-dp-cell.ttv-dp-today { border: 1px solid var(--bg-bg-brand, #32f08c); }
    .ttv-dp-cell.ttv-dp-selected-start, .ttv-dp-cell.ttv-dp-selected-end { background: var(--bg-bg-brand, #32f08c) !important; color: var(--bg-bg-base-secondary, #121314) !important; font-weight: 600; }
    .ttv-dp-cell.ttv-dp-in-range { background: color-mix(in srgb, var(--bg-bg-brand, #32f08c) 20%, transparent); color: var(--bg-bg-brand, #32f08c); }

    .ttv-dp-footer { justify-content: flex-end; border-top: 1px solid var(--border-border-neutral-l2, #ffffff1f); }
    .ttv-range-btn, .ttv-trend-btn, .ttv-dp-btn { cursor: pointer; font-size: 12px; transition: all 0.15s; }
    .ttv-range-btn, .ttv-trend-btn { background: transparent; color: var(--text-text-default, #f5f9fe); border: 1px solid var(--border-border-neutral-l2, #ffffff1f); white-space: nowrap; }
    .ttv-dp-cancel { background: var(--border-border-neutral-l2, #ffffff1f); color: var(--text-text-default, #f5f9fe); }
    .ttv-dp-cancel:hover { background: var(--bg-bg-overlay-l4, #edeff22e); color: var(--text-text-default-hover, var(--text-text-default, #f5f9fe)); }
    .ttv-dp-confirm { background: var(--bg-bg-brand, #32f08c); color: var(--bg-bg-base-secondary, #121314); font-weight: 600; }
    .ttv-dp-confirm:hover:not(:disabled) { background: var(--bg-bg-brand-hover, #0fdc78); }
    .ttv-dp-confirm:disabled { opacity: 0.4; cursor: not-allowed; }

    .ttv-stale-tip { flex-shrink: 0; background: color-mix(in srgb, var(--status-warning-default, #dc8730) 12%, transparent); color: var(--status-warning-default, #dc8730); border-bottom: 1px solid color-mix(in srgb, var(--status-warning-default, #dc8730) 30%, transparent); font-size: 12px; text-align: center; }

    /* 指标组（总积分/总金额）：标签弱化、数值强调；分隔用竖线而非「·」，避免与小数点混淆 */
    .ttv-summary-inline { display: inline-flex; align-items: center; gap: 10px; }
    .ttv-metric { display: inline-flex; align-items: baseline; gap: 4px; white-space: nowrap; }
    .ttv-metric-label { font-size: 11px; font-weight: 400; color: var(--text-text-secondary, #a6aab5); }
    .ttv-metric-value { font-size: 13px; font-weight: 600; letter-spacing: 0.2px; color: var(--text-text-default-hover, var(--text-text-default, #f5f9fe)); }
    .ttv-metric-divider { width: 1px; height: 14px; flex-shrink: 0; background: color-mix(in srgb, var(--text-text-secondary, #a6aab5) 60%, transparent); }
    /* 汇总指标容器共用等宽数字；下钻标题与「按模型统计」标题均使用 */
    .ttv-summary-inline, .ttv-drill-total { font-variant-numeric: tabular-nums; }
    /* 仅读屏可见：为相邻指标补一个停顿符，避免播报时数字连读 */
    .ttv-sr-only { position: absolute; width: 1px; height: 1px; padding: 0; margin: -1px; overflow: hidden; clip: rect(0 0 0 0); white-space: nowrap; border: 0; }
    .ttv-time-time { font-size: 11px; color: var(--text-text-secondary, #a6aab5); }
    .ttv-num, .ttv-date-display-text, .ttv-time-time, .ttv-creditcost-cost { font-variant-numeric: tabular-nums; }

    .ttv-scrollbar::-webkit-scrollbar { width: 8px; height: 8px; background: transparent; }
    .ttv-scrollbar::-webkit-scrollbar-thumb { background: rgba(255, 255, 255, 0.2); border-radius: 4px; }
    .ttv-scrollbar::-webkit-scrollbar-thumb:hover { background: rgba(255, 255, 255, 0.35); }
    .ttv-grid-head, .ttv-grid-row { display: grid; grid-template-columns: var(--ttv-cols); width: min-content; min-width: 100%; }
    .ttv-grid-head, .ttv-grid-row, .ttv-hcell, .ttv-cell { box-sizing: border-box; }
    .ttv-grid-head { position: sticky; top: 0; z-index: 3; }
    .ttv-hcell { display: flex; align-items: center; justify-content: center; background: var(--bg-bg-base-tertiary, #2a2d31); font-size: 13px; font-weight: 500; white-space: nowrap; border-bottom: 1px solid var(--border-border-neutral-l2, #ffffff1f); }
    .ttv-grid-row { align-items: center; border-bottom: 1px solid var(--bg-bg-overlay-l3, #edeff221); }
    .ttv-grid-row:hover { background: var(--bg-bg-overlay-l2, #edeff214); }
    .ttv-cell { font-size: 13px; word-break: break-all; }
    .ttv-center { text-align: center !important; }
    .ttv-num { text-align: right; }
    .ttv-model-cell .ttv-max-tag { display: inline-block; background: color-mix(in srgb, var(--bg-bg-brand, #32f08c) 15%, transparent); color: var(--bg-bg-brand, #32f08c); font-size: 10px; font-weight: 600; border: 1px solid color-mix(in srgb, var(--bg-bg-brand, #32f08c) 50%, transparent); line-height: 1.4; vertical-align: middle; }

    .ttv-time, .ttv-creditcost { display: flex; flex-direction: column; align-items: center; justify-content: center; white-space: nowrap; line-height: 1.3; }
    .ttv-time-date { color: var(--text-text-default-hover, var(--text-text-default, #f5f9fe)); font-size: 12px; }
    .ttv-creditcost-cost { color: var(--text-text-secondary, #a6aab5); font-size: 0.85em; }
    .ttv-preview { display: flex; flex-direction: column; justify-content: center; max-height: 4em; overflow: hidden; }

    .ttv-section-title { display: flex; align-items: center; flex-wrap: wrap; border-left: 3px solid var(--bg-bg-brand, #32f08c); font-size: 13px; font-weight: 600; color: var(--text-text-default-hover, var(--text-text-default, #f5f9fe)); }
    .ttv-model-wrap { flex-shrink: 0; }
    .ttv-model-scroll { --ttv-cols: minmax(140px, 1.4fr) minmax(60px, 0.6fr) minmax(90px, 0.9fr) minmax(110px, 1fr); max-height: 200px; overflow: auto; }

    .ttv-modal-title svg { display: inline-block; vertical-align: -2px; }
    .ttv-chart-modal-body svg { display: block; width: 100%; height: 100%; }
    .ttv-chart-modal-body svg text { pointer-events: none; }
    .ttv-chart-modal-body svg .ttv-trend-group:hover .ttv-trend-bar { fill: var(--bg-bg-brand, #32f08c); }

    .ttv-share-bar { display: flex; height: 10px; border-radius: 5px; margin-bottom: 8px; overflow: hidden; background: var(--bg-bg-overlay-l2, #edeff214); }
    .ttv-share-seg { height: 100%; min-width: 2px; }
    .ttv-share-cell { display: flex; align-items: center; gap: 8px; }
    .ttv-share-mini { flex: 1; height: 6px; min-width: 30px; overflow: hidden; border-radius: 3px; background: var(--bg-bg-overlay-l2, #edeff214); }
    .ttv-share-mini > div { height: 100%; }
    .ttv-share-text { font-size: 12px; white-space: nowrap; color: var(--text-text-secondary, #a6aab5); }

    .ttv-drill { flex-shrink: 0; padding-bottom: 16px; }
    .ttv-chart-modal-body { flex-shrink: 1; min-height: 0; display: flex; overflow: hidden; }
    .ttv-drill-scroll { --ttv-cols: minmax(80px, 0.8fr) minmax(120px, 1.4fr) minmax(110px, 1.2fr) minmax(70px, 0.7fr) minmax(90px, 0.9fr); max-height: min(130px, 18vh); overflow: auto; }
    .ttv-drill-total { display: inline-flex; align-items: center; gap: 10px; }
    .ttv-drill-pager { font-size: 12px; color: var(--text-text-secondary, #a6aab5); }

    .ttv-coef-help-icon { display: inline-flex; align-items: center; justify-content: center; font-weight: 700; vertical-align: middle; line-height: 1; transition: all 0.15s; width: 13px; height: 13px; color: var(--status-warning-default, #dc8730); border: 1px solid var(--status-warning-default, #dc8730); font-size: 9px; cursor: help; }
    .ttv-coef-help-icon:hover { background: color-mix(in srgb, var(--status-warning-default, #dc8730) 15%, transparent); transform: scale(1.15); }

    .ttv-model-scroll .ttv-grid-row { background: var(--bg-bg-base-default, #0a0b0d); }
    .ttv-model-scroll .ttv-grid-row:hover { background: var(--bg-bg-overlay-l2, #edeff214); }

    .ttv-loading, .ttv-empty { text-align: center; color: var(--text-text-secondary, #a6aab5); }
    .ttv-loading { font-size: 13px; align-items: center; }
    .ttv-spinner { width: 32px; height: 32px; border: 3px solid var(--border-border-neutral-l2, #ffffff1f); border-top-color: var(--bg-bg-brand, #32f08c); animation: ttv-spin 0.8s linear infinite; }
    @keyframes ttv-spin { to { transform: rotate(360deg); } }

    .ttv-page-btn, .ttv-page-num { min-width: 32px; height: 28px; background: var(--bg-bg-overlay-l2, #edeff214); color: var(--text-text-default, #f5f9fe); border: 1px solid var(--border-border-neutral-l2, #ffffff1f); cursor: pointer; font-size: 12px; display: inline-flex; align-items: center; justify-content: center; transition: all 0.15s; }
    .ttv-page-btn:hover:not(:disabled), .ttv-page-num:hover:not(.ttv-page-active) { background: var(--bg-bg-overlay-l4, #edeff22e); border-color: var(--border-border-neutral-l3, #ffffff2e); color: var(--text-text-default-hover, var(--text-text-default, #f5f9fe)); }
    .ttv-page-btn:disabled { opacity: 0.4; cursor: not-allowed; }
    .ttv-page-num.ttv-page-active { background: var(--bg-bg-brand, #32f08c); border-color: var(--bg-bg-brand, #32f08c); color: var(--bg-bg-base-secondary, #121314); font-weight: 600; }
    .ttv-page-ellipsis, .ttv-empty-sub { color: var(--text-text-tertiary, #787d87); font-size: 12px; }
  `;
  document.head.appendChild(style);
})();
