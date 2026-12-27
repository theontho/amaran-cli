const $ = (id) => document.getElementById(id);
const esc = (value) =>
  String(value).replace(
    /[&<>"']/g,
    (character) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[character]
  );
let health,
  settings,
  status,
  circadian,
  capture,
  eventStream = null,
  sseConnected = false,
  sseSuspendTimer = null,
  pollTimer = null,
  pollIntervalCurrentMs = 0,
  authRequired = false,
  circadianSettingsDirty = false,
  circadianDirty = false,
  statusLive = false,
  statusRefreshing = false,
  circadianRefreshing = false,
  metadataRefreshing = false;
const simulatedKelvin = {};
const SLIDER_DEBOUNCE_MS = 140,
  SLIDER_MAX_WAIT_MS = 350,
  OVERRIDE_NEVER = Number.MAX_SAFE_INTEGER,
  SSE_SUSPEND_GRACE_MS = 5000,
  SSE_RECONCILE_SECONDS = 60,
  FLEET_ACTION_CONCURRENCY = 6;
const sliderChannels = new Map(),
  lightRevision = {},
  cardNodes = new Map(),
  overrideUntil = {};
const log = (label, value) => {
  notify(label, value);
  $('log').textContent =
    new Date().toLocaleTimeString() +
    ' ' +
    label +
    '\n' +
    (value === undefined ? '' : JSON.stringify(value, null, 2)) +
    '\n\n' +
    $('log').textContent;
};
function showAuthGate(visible, message = '') {
  authRequired = visible;
  const gate = $('auth-gate');
  if (gate) gate.hidden = !visible;
  const err = $('auth-error');
  if (err) err.textContent = message;
  if (visible) {
    cancelSseSuspend();
    closeEventStream();
    stopPolling();
    const logout = $('auth-logout');
    if (logout) logout.hidden = true;
  }
}
async function api(path, options = {}) {
  const { timeoutMs = 15000, ...request } = options;
  const response = await fetch(path, {
    headers: { 'content-type': 'application/json' },
    ...request,
    signal: request.signal ?? AbortSignal.timeout(timeoutMs),
  });
  const data = await response.json();
  if (response.status === 401 || data.authRequired) {
    showAuthGate(true, data.error || 'Authentication required');
    throw new Error(data.error || 'Authentication required');
  }
  if (!response.ok || data.ok === false) throw new Error(data.error || response.statusText);
  return data.result ?? data.data ?? data;
}
const FONT_KEY = 'amaran-font';
function applyFont(font) {
  const normalized = font === 'atkinson-hyperlegible' ? 'atkinson-hyperlegible' : 'system';
  if (typeof document !== 'undefined' && document.documentElement?.dataset) {
    document.documentElement.dataset.font = normalized;
  }
  try {
    localStorage.setItem(FONT_KEY, normalized);
  } catch {}
}
try {
  const cachedFont = localStorage.getItem(FONT_KEY);
  if (cachedFont === 'atkinson-hyperlegible') applyFont(cachedFont);
} catch {}
let selection = null;
const SELECTION_KEY = 'amaran-selection';
try {
  const saved = JSON.parse(localStorage.getItem(SELECTION_KEY));
  if (Array.isArray(saved)) selection = new Set(saved);
} catch {}
const fixtureOrder = () => {
  const keys = (health?.lights || []).map((light) => light.key),
    order = settings?.fixtureOrder || [];
  return [...order.filter((key) => keys.includes(key)), ...keys.filter((key) => !order.includes(key))];
};
const connectedOrder = () => fixtureOrder().filter((key) => !lightByKey(key)?.disconnected);
const targetKeys = () => {
  const keys = connectedOrder();
  return selection ? keys.filter((key) => selection.has(key)) : keys;
};
const selected = () => {
  const connected = connectedOrder(),
    keys = targetKeys();
  return connected.length > 0 && (!selection || keys.length === connected.length)
    ? 'all'
    : keys.length === 1
      ? keys[0]
      : null;
};
const targets = () => {
  const keys = targetKeys();
  if (!keys.length) throw new Error('Select at least one light');
  return selected() === 'all' ? 'all' : keys;
};
const lightByKey = (key) => health?.lights?.find((light) => light.key === key);
async function lightAction(action, args = {}) {
  return runPlanned(() => ({ action, args }));
}
const sendBatch = (group) =>
  group.keys.length === 1
    ? api('/lights/' + encodeURIComponent(group.keys[0]) + '/' + group.action, {
        method: 'POST',
        body: JSON.stringify(group.args),
      })
    : api('/batch', {
        method: 'POST',
        body: JSON.stringify({ targets: group.all ? 'all' : group.keys, action: group.action, args: group.args }),
      });
async function runPlanned(plan, send = sendBatch) {
  const keys = targetKeys();
  if (!keys.length) throw new Error('Select at least one light');
  const groups = new Map(),
    skipped = {},
    notes = {};
  for (const key of keys) {
    const light = lightByKey(key),
      step = light ? plan(light) : { skip: 'unknown fixture' };
    if (!step || step.skip) {
      skipped[key] = step?.skip || 'not supported';
      continue;
    }
    if (step.note) notes[key] = step.note;
    const id = JSON.stringify([step.action, step.args]);
    if (!groups.has(id)) groups.set(id, { action: step.action, args: step.args, keys: [] });
    groups.get(id).keys.push(key);
  }
  const describe = (map) => {
    const byText = new Map();
    for (const [key, text] of Object.entries(map)) byText.set(text, [...(byText.get(text) || []), fixtureName(key)]);
    return [...byText].map(([text, names]) => names.join(', ') + ' (' + text + ')').join('; ');
  };
  if (!groups.size) throw new Error('No selected light can do this — ' + describe(skipped));
  const total = connectedOrder().length,
    list = [...groups.values()];
  for (const group of list) group.all = group.keys.length === total;
  const settled = await Promise.allSettled(list.map((group) => send(group, list.length)));
  const applied = {},
    failed = {};
  list.forEach((group, index) => {
    for (const key of group.keys) {
      if (settled[index].status === 'fulfilled') applied[key] = group.action;
      else failed[key] = settled[index].reason?.message || String(settled[index].reason);
    }
  });
  if (!Object.keys(applied).length) throw new Error(describe(failed));
  const partial = Object.keys(skipped).length > 0 || Object.keys(failed).length > 0,
    summary = [
      Object.keys(skipped).length ? 'Skipped ' + describe(skipped) : '',
      Object.keys(failed).length ? 'Failed ' + describe(failed) : '',
      Object.keys(notes).length ? describe(notes) : '',
    ]
      .filter(Boolean)
      .join(' · ');
  return {
    applied,
    skipped,
    failed,
    notes,
    partial,
    summary,
    results: settled.map((outcome, index) => ({
      targets: list[index].keys,
      action: list[index].action,
      ...(outcome.status === 'fulfilled' ? { result: outcome.value } : { error: failed[list[index].keys[0]] }),
    })),
  };
}
async function act(label, fn) {
  try {
    const value = await fn();
    log(label, value);
    toast(label, value?.partial ? 'warn' : 'ok', value?.summary || undefined);
    await refreshStatus();
  } catch (error) {
    log('ERROR: ' + label, { error: error.message });
  }
}
function fixtureName(key) {
  return settings?.fixtureLabels?.[key] || health?.lights?.find((light) => light.key === key)?.name || key;
}
function interpolateLux(calibration, kelvin) {
  if (typeof calibration === 'number') return calibration;
  const points = Object.entries(calibration || {})
    .map(([cct, lux]) => ({ cct: +cct, lux: +lux }))
    .filter((point) => Number.isFinite(point.cct) && Number.isFinite(point.lux))
    .sort((a, b) => a.cct - b.cct);
  if (!points.length) return null;
  if (kelvin <= points[0].cct) return points[0].lux;
  if (kelvin >= points.at(-1).cct) return points.at(-1).lux;
  for (let index = 0; index < points.length - 1; index++) {
    const left = points[index],
      right = points[index + 1];
    if (kelvin >= left.cct && kelvin <= right.cct)
      return left.lux + ((kelvin - left.cct) * (right.lux - left.lux)) / (right.cct - left.cct);
  }
  return null;
}
function cardLux(light, state, kelvin, brightness, simulated = false) {
  if (state?.sleep) return 0;
  if (state?.mode !== 'cct' && !simulated) return null;
  const full = interpolateLux(light.luxCalibration, kelvin);
  return full === null ? null : Math.round((full * brightness) / 100);
}
function brightnessFromLux(light, kelvin, lux) {
  const full = interpolateLux(light.luxCalibration, kelvin);
  return full === null ? null : Math.max(0, Math.min(100, Math.round((lux / full) * 100)));
}
function luxLabel(value) {
  return value === null ? 'Est. lux —' : 'Est. ' + value.toLocaleString() + ' lx';
}
function statusClass(element, value) {
  element.className = value;
}
const shortLux = (value) => (value >= 1000 ? Math.round(value / 100) / 10 + 'k lx' : Math.round(value) + ' lx');
function syncRangeCss(input, text) {
  if (!input) return;
  input.style?.setProperty?.('--attr-min', input.min === '' ? '0' : String(input.min));
  input.style?.setProperty?.('--attr-max', input.max === '' ? '100' : String(input.max));
  input.style?.setProperty?.('--control-value', String(input.value));
  if (text !== undefined && input.setAttribute) input.setAttribute('aria-valuetext', text);
}
async function settleSliderWrites(key) {
  const channels = ['brightness', 'kelvin'].map((channel) => sliderChannel(key, channel));
  for (const ch of channels) {
    clearChannelTimer(ch);
    ch.pending = null;
    ch.firstPendingAt = 0;
  }
  const deadline = Date.now() + 16000;
  while (channels.some((ch) => ch.inFlight) && Date.now() < deadline)
    await new Promise((resolve) => setTimeout(resolve, 50));
}
function sliderChannel(key, channel) {
  const id = key + ':' + channel;
  let ch = sliderChannels.get(id);
  if (!ch) {
    ch = {
      key,
      channel,
      dragging: false,
      luxDragging: false,
      keyboard: false,
      inFlight: false,
      timer: null,
      firstPendingAt: 0,
      pending: null,
      sentValue: undefined,
      lastDispatchedValue: undefined,
      version: 0,
    };
    sliderChannels.set(id, ch);
  }
  return ch;
}
function isChannelActive(key, channel) {
  const ch = sliderChannels.get(key + ':' + channel);
  return !!(ch && (ch.dragging || ch.inFlight || ch.pending || ch.timer !== null));
}
function isLightEditing(key) {
  return isChannelActive(key, 'brightness') || isChannelActive(key, 'kelvin');
}
function hasActiveSliders() {
  for (const ch of sliderChannels.values())
    if (ch.dragging || ch.inFlight || ch.pending || ch.timer !== null) return true;
  return false;
}
function clearChannelTimer(ch) {
  if (ch.timer !== null) {
    clearTimeout(ch.timer);
    ch.timer = null;
  }
}
function setCardSyncing(key) {
  const card = cardNodes.get(key);
  card?._setSyncing?.(isChannelActive(key, 'brightness'), isChannelActive(key, 'kelvin'));
}
function overrideRemainingMs(key) {
  const until = overrideUntil[key] || 0;
  return until >= OVERRIDE_NEVER ? OVERRIDE_NEVER : Math.max(0, until - Date.now());
}
function formatHold(ms) {
  if (ms >= OVERRIDE_NEVER) return 'no expiry';
  const minutes = Math.ceil(ms / 60000);
  if (minutes <= 1) return '<1m';
  if (minutes < 60) return minutes + 'm';
  const hours = Math.floor(minutes / 60),
    rem = minutes % 60;
  return rem ? hours + 'h ' + rem + 'm' : hours + 'h';
}
function applyOverrideMap(map) {
  if (!map || typeof map !== 'object') return;
  const now = Date.now();
  for (const [key, ms] of Object.entries(map))
    overrideUntil[key] = ms === 'never' || ms === null || ms >= OVERRIDE_NEVER ? OVERRIDE_NEVER : ms > 0 ? now + ms : 0;
  for (const key of cardNodes.keys()) syncCardCircadian(key);
}
function applyManualHoldLocally(key) {
  const configured = circadian?.settings?.manualOverrideMinutes;
  if (configured === null) {
    overrideUntil[key] = OVERRIDE_NEVER;
    return;
  }
  if (configured === 0) return;
  const minutes = configured ?? 30;
  overrideUntil[key] = Math.max(overrideUntil[key] || 0, Date.now() + minutes * 60000);
}
function syncCardCircadian(key) {
  cardNodes.get(key)?._syncCircadian?.();
}
function circadianTargetForLight(light) {
  const target = circadian?.current || circadian?.service?.lastTarget;
  if (!target || !light) return null;
  const s = circadian?.settings || {};
  const caps = light.capabilities;
  let kelvin = target.cct;
  if (kelvin < caps.cct_min && s.extendCctBelowNative === false) kelvin = caps.cct_min;
  if (kelvin > caps.cct_max && s.extendCctAboveNative === false) kelvin = caps.cct_max;
  const brightness = Math.min(target.intensity, s.circadianMaxByLight?.[light.key] ?? 100);
  return { kelvin, brightness };
}
async function applyCircadianNow(key) {
  if (circadian?.settings?.enabled === false) return;
  const light = health?.lights?.find((item) => item.key === key);
  const target = circadianTargetForLight(light);
  if (!target) return;
  for (const channel of ['brightness', 'kelvin']) {
    const ch = sliderChannels.get(key + ':' + channel);
    if (ch) {
      clearChannelTimer(ch);
      ch.pending = null;
    }
  }
  const auto = await api('/lights/' + encodeURIComponent(key) + '/auto-cct', {
    method: 'POST',
    body: JSON.stringify(target),
  });
  log('Apply circadian to ' + fixtureName(key), auto);
  if (!auto?.skipped && auto?.state)
    applyVerifiedLightState(key, auto.state, auto.strategy === 'hsi' ? target.kelvin : undefined);
}
async function mapBounded(items, limit, worker) {
  const results = new Array(items.length);
  let next = 0;
  const count = Math.min(limit, items.length);
  await Promise.all(
    Array.from({ length: count }, async () => {
      while (next < items.length) {
        const index = next++;
        results[index] = await worker(items[index], index);
      }
    })
  );
  return results;
}
async function applyCircadianBatch(keys) {
  if (circadian?.settings?.enabled === false || !keys.length) return;
  if (!health?.features?.automaticCctBatch) {
    await mapBounded(keys, FLEET_ACTION_CONCURRENCY, (key) => applyCircadianNow(key));
    return;
  }
  const groups = new Map(),
    total = connectedOrder().length;
  for (const key of keys) {
    const light = lightByKey(key),
      target = circadianTargetForLight(light);
    if (!target) continue;
    for (const channel of ['brightness', 'kelvin']) {
      const ch = sliderChannels.get(key + ':' + channel);
      if (ch) {
        clearChannelTimer(ch);
        ch.pending = null;
      }
    }
    const id = target.kelvin + ':' + target.brightness;
    if (!groups.has(id)) groups.set(id, { target, keys: [] });
    groups.get(id).keys.push(key);
  }
  await mapBounded([...groups.values()], FLEET_ACTION_CONCURRENCY, async (group) => {
    const auto = await api('/auto-cct', {
      method: 'POST',
      body: JSON.stringify({
        targets: group.keys.length === total ? 'all' : group.keys,
        kelvin: group.target.kelvin,
        brightness: group.target.brightness,
      }),
    });
    log('Apply circadian batch', auto);
    const states = auto?.results || auto?.states;
    if (states && typeof states === 'object') {
      for (const key of group.keys) {
        const entry = states[key];
        const nextState = entry?.state ?? (entry?.intensity !== undefined ? entry : undefined);
        if (nextState && !entry?.skipped)
          applyVerifiedLightState(key, nextState, entry?.strategy === 'hsi' ? group.target.kelvin : undefined);
      }
    }
  });
}
async function refreshOverrides() {
  if (!health?.lights?.length) return;
  try {
    applyOverrideMap(await api('/overrides', { method: 'POST', body: '{"targets":"all"}', timeoutMs: 3000 }));
  } catch {}
}
function applyVerifiedLightState(key, nextState, requestedSimulatedKelvin) {
  if (!nextState || typeof nextState !== 'object') return;
  lightRevision[key] = (lightRevision[key] || 0) + 1;
  if (!status)
    status = {
      version: 1,
      updatedAt: nextState.observedAt || new Date().toISOString(),
      connected: true,
      lighting: {},
      fans: {},
      simulatedCct: {},
      estimatedLux: {},
    };
  status.connected = true;
  status.updatedAt = nextState.observedAt || new Date().toISOString();
  status.lighting = { ...status.lighting, [key]: nextState };
  status.simulatedCct = { ...status.simulatedCct };
  status.estimatedLux = { ...status.estimatedLux };
  const light = health?.lights?.find((item) => item.key === key);
  if (nextState.mode === 'hsi') {
    if (requestedSimulatedKelvin !== undefined) {
      simulatedKelvin[key] = requestedSimulatedKelvin;
      status.simulatedCct[key] = requestedSimulatedKelvin;
    }
  } else {
    delete simulatedKelvin[key];
    status.simulatedCct[key] = null;
  }
  if (light) {
    const simulated =
      nextState.mode === 'hsi' ? pickSimulated(status.simulatedCct[key], simulatedKelvin[key]) : undefined;
    const kelvin =
      simulated ?? nextState.cct ?? Math.max(light.capabilities.cct_min, Math.min(light.capabilities.cct_max, 3200));
    status.estimatedLux[key] = cardLux(light, nextState, kelvin, nextState.intensity / 10, simulated !== undefined);
  }
  statusLive = true;
  syncSingleCard(key);
  $('updated').textContent = 'Updated ' + new Date(status.updatedAt).toLocaleTimeString();
}
function scheduleChannelFlush(ch, immediate) {
  clearChannelTimer(ch);
  if (ch.inFlight || !ch.pending) return;
  if (immediate) {
    ch.firstPendingAt = 0;
    void flushSliderChannel(ch);
    return;
  }
  const now = Date.now();
  if (!ch.firstPendingAt) ch.firstPendingAt = now;
  const elapsed = now - ch.firstPendingAt;
  const delay = elapsed >= SLIDER_MAX_WAIT_MS ? 0 : Math.min(SLIDER_DEBOUNCE_MS, SLIDER_MAX_WAIT_MS - elapsed);
  if (delay === 0) {
    ch.firstPendingAt = 0;
    void flushSliderChannel(ch);
  } else {
    ch.timer = setTimeout(() => {
      ch.timer = null;
      ch.firstPendingAt = 0;
      void flushSliderChannel(ch);
    }, delay);
  }
}
function queueSliderChange(key, channel, value, label, request, immediate, simulated = false) {
  const ch = sliderChannel(key, channel);
  if (ch.inFlight && ch.sentValue === value) {
    ch.pending = null;
    clearChannelTimer(ch);
    setCardSyncing(key);
    return;
  }
  if (immediate && !ch.pending && ch.lastDispatchedValue === value) {
    if (!ch.inFlight) ch.lastDispatchedValue = undefined;
    setCardSyncing(key);
    syncSingleCard(key);
    return;
  }
  ch.version++;
  ch.pending = { value, label, request, simulated, version: ch.version };
  setCardSyncing(key);
  scheduleChannelFlush(ch, immediate && !ch.keyboard);
}
async function flushSliderChannel(ch) {
  if (ch.inFlight || !ch.pending) return;
  const job = ch.pending;
  ch.pending = null;
  if (job.value === ch.lastDispatchedValue && ch.dragging) {
    setCardSyncing(ch.key);
    return;
  }
  ch.inFlight = true;
  ch.sentValue = job.value;
  ch.lastDispatchedValue = job.value;
  setCardSyncing(ch.key);
  try {
    const result = await job.request();
    log(job.label, result);
    applyManualHoldLocally(ch.key);
    applyVerifiedLightState(ch.key, result, ch.channel === 'kelvin' && job.simulated ? job.value : undefined);
  } catch (error) {
    ch.lastDispatchedValue = undefined;
    log('ERROR: ' + job.label, { error: error.message });
  } finally {
    ch.inFlight = false;
    ch.sentValue = undefined;
    if (ch.pending) {
      scheduleChannelFlush(ch, !ch.dragging && !ch.keyboard);
    } else {
      setCardSyncing(ch.key);
      syncSingleCard(ch.key);
    }
  }
}
function renderCircadian() {
  if (!circadian) return;
  const service = circadian.service,
    current = circadian.current,
    schedule = circadian.schedule;
  $('circadian-generated').textContent = 'Updated ' + new Date(circadian.generatedAt).toLocaleTimeString();
  $('circadian-active').textContent = service.healthy ? 'Active' : service.active ? 'Loaded, waiting' : 'Inactive';
  statusClass($('circadian-active'), service.healthy ? 'good' : service.active ? 'warn' : 'bad');
  $('circadian-last-run').textContent = service.lastRunAt
    ? 'Last run ' + new Date(service.lastRunAt).toLocaleTimeString()
    : 'No recorded run';
  const target = service.lastTarget || current;
  $('circadian-target').textContent = target ? Math.round(target.cct) + ' K · ' + target.intensity + '%' : '—';
  const applied = status?.lighting ? Object.values(status.lighting)[0] : undefined;
  $('circadian-applied').textContent =
    applied?.cct !== undefined
      ? 'Applied ' + applied.cct + ' K · ' + applied.intensity / 10 + '%'
      : 'No fixture readback';
  $('circadian-curve').textContent = (current?.curve || service.curve || 'Unknown').replaceAll('-', ' ');
  if (schedule?.points?.length) {
    const intensities = schedule.points.map((point) => point.intensity),
      ccts = schedule.points.map((point) => point.cct),
      sunlight = schedule.points.map((point) => point.sunlightLux || 0),
      capacity = schedule.points.map((point) => point.systemCapacityLux || 0);
    $('circadian-bounds').textContent =
      Math.min(...ccts) +
      '–' +
      Math.max(...ccts) +
      ' K · ' +
      Math.min(...intensities) +
      '–' +
      Math.max(...intensities) +
      '% · Sun ' +
      shortLux(Math.max(...sunlight)) +
      (Math.max(...capacity) > 0 ? ' · System ' + shortLux(Math.max(...capacity)) : '');
  } else $('circadian-bounds').textContent = circadian.calculationError || 'Schedule unavailable';
  $('circadian-weather').textContent = service.weatherConfigured
    ? current?.weatherActive
      ? 'Active'
      : 'Configured, unavailable'
    : 'Off';
  statusClass($('circadian-weather'), current?.weatherActive ? 'good' : service.weatherConfigured ? 'warn' : '');
  const weather = [];
  if (current?.cloudCover !== undefined) weather.push(Math.round(current.cloudCover * 100) + '% cloud');
  if (current?.precipitation) weather.push(current.precipitation);
  if (current?.weatherDataSource) weather.push(current.weatherDataSource);
  if (current?.weatherEffect) {
    const effect = current.weatherEffect;
    weather.push(
      'effect ' +
        (effect.intensityDelta >= 0 ? '+' : '') +
        effect.intensityDelta +
        '%' +
        (effect.cctDelta ? (effect.cctDelta >= 0 ? ' · +' : ' · ') + effect.cctDelta + ' K' : '') +
        (effect.sunlightLuxDelta !== undefined
          ? ' · ' + (effect.sunlightLuxDelta >= 0 ? '+' : '') + effect.sunlightLuxDelta.toLocaleString() + ' lx'
          : '') +
        ' vs clear'
    );
  }
  $('circadian-weather-detail').textContent = weather.join(' · ') || 'No weather adjustment';
  if (!circadianSettingsDirty && circadian.settings) {
    const value = circadian.settings;
    $('circadian-setting-enabled').checked = value.enabled;
    $('circadian-setting-curve').value = value.curve;
    $('circadian-setting-weather').checked = value.weather;
    $('circadian-setting-interval').value = value.intervalSeconds;
    $('circadian-setting-cct-min').value = value.cctMin;
    $('circadian-setting-cct-max').value = value.cctMax;
    $('circadian-setting-extend-below').checked = value.extendCctBelowNative;
    $('circadian-setting-extend-above').checked = value.extendCctAboveNative;
    $('circadian-setting-intensity-min').value = value.intensityMin;
    $('circadian-setting-intensity-max').value = value.intensityMax;
    $('circadian-setting-latitude').value = value.latitude ?? '';
    $('circadian-setting-longitude').value = value.longitude ?? '';
    const neverOverride = value.manualOverrideMinutes === null;
    $('circadian-setting-override-never').checked = neverOverride;
    $('circadian-setting-override-minutes').disabled = neverOverride;
    if (!neverOverride) $('circadian-setting-override-minutes').value = value.manualOverrideMinutes ?? 30;
  }
  renderCircadianGraph(schedule);
  renderCircadianTargetsTable();
  if (
    browserUi() &&
    document.documentElement.dataset.view === 'circadian' &&
    !circadianTable &&
    !circadianTableLoading
  ) {
    void refreshCircadianTable();
  }
}
function renderCircadianGraph(schedule) {
  const svg = $('circadian-graph'),
    tooltip = $('circadian-tooltip');
  if (!schedule?.points?.length) {
    svg.innerHTML = '<text x="550" y="150" text-anchor="middle" fill="#9ca9a1">Schedule unavailable</text>';
    return;
  }
  const points = schedule.points,
    width = 1100,
    height = 300,
    left = 64,
    right = 112,
    top = 22,
    bottom = 42,
    plotWidth = width - left - right,
    plotHeight = height - top - bottom,
    minCct = Math.min(...points.map((point) => point.cct)),
    maxCct = Math.max(...points.map((point) => point.cct)),
    cctSpan = Math.max(1, maxCct - minCct),
    intensityLimit = Math.max(0, Math.min(100, schedule.intensityLimit ?? 100)),
    sunlightValues = points.map((point) => point.sunlightLux ?? point.lightOutput ?? 0),
    capacityValues = points.map((point) => point.systemCapacityLux ?? 0),
    luxScale = Math.max(10000, Math.ceil(Math.max(...sunlightValues, ...capacityValues) / 10000) * 10000);
  const x = (index) => left + (index / (points.length - 1)) * plotWidth,
    yCct = (value) => top + ((maxCct - value) / cctSpan) * plotHeight,
    yIntensity = (value) => top + ((100 - value) / 100) * plotHeight,
    yLux = (value) => top + ((luxScale - value) / luxScale) * plotHeight,
    line = (values) => values.map((value, index) => x(index).toFixed(1) + ',' + value.toFixed(1)).join(' '),
    kelvin = line(points.map((point) => yCct(point.cct))),
    intensity = line(points.map((point) => yIntensity(point.intensity))),
    sunlight = line(sunlightValues.map(yLux)),
    capacity = line(capacityValues.map(yLux)),
    limitY = yIntensity(intensityLimit),
    now = Date.now(),
    currentIndex = points.reduce(
      (best, point, index) =>
        Math.abs(Date.parse(point.time) - now) < Math.abs(Date.parse(points[best].time) - now) ? index : best,
      0
    ),
    grid = [0, 0.25, 0.5, 0.75, 1]
      .map((factor) => {
        const y = top + factor * plotHeight;
        return '<line x1="' + left + '" y1="' + y + '" x2="' + (width - right) + '" y2="' + y + '" stroke="#26302b"/>';
      })
      .join(''),
    labels = [0, 6, 12, 18, 24]
      .map((hour) => {
        const index = Math.min(points.length - 1, Math.round((hour / 24) * (points.length - 1)));
        return (
          '<text x="' +
          x(index) +
          '" y="' +
          (height - 14) +
          '" text-anchor="middle" fill="#9ca9a1" font-size="12">' +
          String(hour).padStart(2, '0') +
          ':00</text>'
        );
      })
      .join(''),
    capacityLine =
      Math.max(...capacityValues) > 0
        ? '<polyline points="' + capacity + '" fill="none" stroke="#c99cff" stroke-width="2" stroke-dasharray="7 5"/>'
        : '';
  svg.innerHTML =
    grid +
    '<text x="10" y="' +
    (top + 5) +
    '" fill="#79f2a7" font-size="12">' +
    maxCct +
    ' K</text><text x="10" y="' +
    (top + plotHeight) +
    '" fill="#79f2a7" font-size="12">' +
    minCct +
    ' K</text><text x="' +
    (width - 62) +
    '" y="' +
    (top + 5) +
    '" text-anchor="end" fill="#ffbb55" font-size="12">100%</text><text x="' +
    (width - 62) +
    '" y="' +
    (top + plotHeight) +
    '" text-anchor="end" fill="#ffbb55" font-size="12">0%</text><text x="' +
    (width - 5) +
    '" y="' +
    (top + 5) +
    '" text-anchor="end" fill="#62c6ff" font-size="12">' +
    shortLux(luxScale) +
    '</text><text x="' +
    (width - 5) +
    '" y="' +
    (top + plotHeight) +
    '" text-anchor="end" fill="#62c6ff" font-size="12">0 lx</text>' +
    labels +
    '<line x1="' +
    left +
    '" y1="' +
    limitY +
    '" x2="' +
    (width - right) +
    '" y2="' +
    limitY +
    '" stroke="#ffbb55" stroke-width="2" stroke-dasharray="6 6" opacity=".75"/><text x="' +
    (width - right - 4) +
    '" y="' +
    (limitY - 6) +
    '" text-anchor="end" fill="#ffbb55" font-size="12">' +
    intensityLimit +
    '% service limit</text><polyline points="' +
    sunlight +
    '" fill="none" stroke="#62c6ff" stroke-width="3"/>' +
    capacityLine +
    '<polyline points="' +
    kelvin +
    '" fill="none" stroke="#79f2a7" stroke-width="3"/><polyline points="' +
    intensity +
    '" fill="none" stroke="#ffbb55" stroke-width="3"/><line x1="' +
    x(currentIndex) +
    '" y1="' +
    top +
    '" x2="' +
    x(currentIndex) +
    '" y2="' +
    (top + plotHeight) +
    '" stroke="#eef5f0" stroke-dasharray="5 5" opacity=".65"/><line id="circadian-crosshair" x1="0" y1="' +
    top +
    '" x2="0" y2="' +
    (top + plotHeight) +
    '" stroke="#eef5f0" opacity="0"/><circle id="circadian-k-dot" r="5" fill="#79f2a7" opacity="0"/><circle id="circadian-i-dot" r="5" fill="#ffbb55" opacity="0"/><circle id="circadian-sun-dot" r="5" fill="#62c6ff" opacity="0"/>';
  const show = (event) => {
    const box = svg.getBoundingClientRect(),
      ratio = Math.max(0, Math.min(1, (event.clientX - box.left) / box.width)),
      index = Math.round(ratio * (points.length - 1)),
      point = points[index],
      px = x(index),
      cross = $('circadian-crosshair'),
      kdot = $('circadian-k-dot'),
      idot = $('circadian-i-dot'),
      sdot = $('circadian-sun-dot'),
      sunLux = point.sunlightLux ?? point.lightOutput ?? 0;
    cross.setAttribute('x1', px);
    cross.setAttribute('x2', px);
    cross.setAttribute('opacity', '1');
    kdot.setAttribute('cx', px);
    kdot.setAttribute('cy', yCct(point.cct));
    kdot.setAttribute('opacity', '1');
    idot.setAttribute('cx', px);
    idot.setAttribute('cy', yIntensity(point.intensity));
    idot.setAttribute('opacity', '1');
    sdot.setAttribute('cx', px);
    sdot.setAttribute('cy', yLux(sunLux));
    sdot.setAttribute('opacity', '1');
    tooltip.hidden = false;
    tooltip.innerHTML =
      '<strong>' +
      new Date(point.time).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' }) +
      '</strong><span class="graph-tip-row graph-tip-kelvin">' +
      point.cct +
      ' K</span><span class="graph-tip-row graph-tip-intensity">Natural ' +
      point.intensity +
      '%</span><span class="graph-tip-row graph-tip-applied">Service applies ' +
      point.appliedIntensity +
      '%</span><span class="graph-tip-row graph-tip-sunlight">Actual sunlight ' +
      Math.round(sunLux).toLocaleString() +
      ' lx</span>' +
      (point.systemCapacityLux !== undefined
        ? '<span class="graph-tip-row graph-tip-capacity">System capacity ' +
          Math.round(point.systemCapacityLux).toLocaleString() +
          ' lx</span>'
        : '');
    tooltip.style.left = Math.min(box.width - 210, Math.max(8, event.clientX - box.left + 12)) + 'px';
    tooltip.style.top = Math.max(8, event.clientY - box.top - 112) + 'px';
  };
  svg.onpointermove = show;
  svg.onpointerdown = show;
  svg.onpointerleave = () => {
    tooltip.hidden = true;
    for (const id of ['circadian-crosshair', 'circadian-k-dot', 'circadian-i-dot', 'circadian-sun-dot'])
      $(id)?.setAttribute('opacity', '0');
  };
}
function pickSimulated(read, requested) {
  return read != null && requested !== undefined && Math.abs(read - requested) <= 100 ? requested : (read ?? requested);
}
function createFixtureCard(light) {
  const card = document.createElement('article');
  card.className = 'card';
  card.setAttribute?.('data-card-key', light.key);
  card.innerHTML =
    '<div class="card-head"><span class="swatch" data-card-swatch aria-hidden="true"></span><div class="card-title"><h3 data-card-name></h3><p data-card-meta></p></div><button data-card-power></button></div><p data-card-summary class="off"></p><p data-card-metrics><strong data-card-lux></strong><span data-card-fan></span></p><label class="card-circadian" data-card-circadian-wrap><input data-card-circadian-follow type="checkbox"><span data-card-circadian-label>Circadian</span></label><div class="card-controls"><label>Brightness <input data-card-brightness type="range" min="0" max="100" step="1" value="0"><output data-card-brightness-output>0%</output></label><label>Lux target <input data-card-lux-target type="range" min="0" max="1" step="1" value="0"><output data-card-lux-output>—</output></label><label>Kelvin <input data-card-kelvin type="range" min="2500" max="7500" step="100" value="3200"><output data-card-kelvin-output>3200K</output></label></div><div class="card-away" data-card-away hidden><p class="card-away-note">Marked disconnected (away) — skipped by circadian, polling &amp; bulk commands.</p><div class="card-away-actions"><button type="button" class="primary" data-card-reconnect>Reconnect</button><button type="button" class="secondary" data-card-force-reconnect hidden>Force reconnect</button></div></div><div class="card-footer" data-card-footer><button type="button" class="card-disconnect-btn" data-card-disconnect>Disconnect (away)</button></div>';
  const nameEl = card.querySelector('[data-card-name]'),
    metaEl = card.querySelector('[data-card-meta]'),
    powerBtn = card.querySelector('[data-card-power]'),
    summaryEl = card.querySelector('[data-card-summary]'),
    metricsEl = card.querySelector('[data-card-metrics]'),
    luxOutput = card.querySelector('[data-card-lux]'),
    fanEl = card.querySelector('[data-card-fan]'),
    circadianWrap = card.querySelector('[data-card-circadian-wrap]'),
    followInput = card.querySelector('[data-card-circadian-follow]'),
    followLabel = card.querySelector('[data-card-circadian-label]'),
    controlsWrap = card.querySelector('.card-controls'),
    awayWrap = card.querySelector('[data-card-away]'),
    footerWrap = card.querySelector('[data-card-footer]'),
    disconnectBtn = card.querySelector('[data-card-disconnect]'),
    reconnectBtn = card.querySelector('[data-card-reconnect]'),
    forceReconnectBtn = card.querySelector('[data-card-force-reconnect]'),
    brightnessInput = card.querySelector('[data-card-brightness]'),
    brightnessOutput = card.querySelector('[data-card-brightness-output]'),
    luxInput = card.querySelector('[data-card-lux-target]'),
    luxTargetOutput = card.querySelector('[data-card-lux-output]'),
    kelvinInput = card.querySelector('[data-card-kelvin]'),
    kelvinOutput = card.querySelector('[data-card-kelvin-output]');
  const ctx = {
    light,
    state: undefined,
    fan: undefined,
    powerBusy: false,
    overrideBusy: false,
    connectBusy: false,
    forceOffered: false,
  };
  card._ctx = ctx;
  const updateControls = (source) => {
    const light = ctx.light,
      state = ctx.state;
    const value = +kelvinInput.value,
      usesSimulation = value < light.capabilities.cct_min || value > light.capabilities.cct_max,
      full = interpolateLux(light.luxCalibration, value),
      estimated = full === null ? null : Math.round((full * +brightnessInput.value) / 100);
    const kelvinText = (usesSimulation ? 'Simulated ' : '') + value + 'K';
    brightnessOutput.value = brightnessInput.value + '%';
    kelvinOutput.value = kelvinText;
    luxOutput.textContent = luxLabel(state?.sleep ? 0 : estimated);
    const live = statusLive && status?.connected && Boolean(state);
    luxInput.disabled = !live || full === null;
    luxInput.max = String(Math.max(1, Math.round(full ?? 1)));
    const luxDragging = sliderChannel(light.key, 'brightness').luxDragging;
    if (source !== 'lux' && source !== 'lux-preserve' && !luxDragging)
      luxInput.value = String(Math.min(+luxInput.max, estimated ?? 0));
    const luxText = full === null ? '—' : Math.round(+luxInput.value).toLocaleString() + ' lx';
    luxTargetOutput.value = luxText;
    syncRangeCss(brightnessInput, brightnessInput.value + '%');
    syncRangeCss(luxInput, luxText);
    syncRangeCss(kelvinInput, kelvinText);
  };
  const bindDrag = (input, channel, isLux = false) => {
    const endDrag = () => {
      const ch = sliderChannel(ctx.light.key, channel);
      if (!ch.dragging) return;
      ch.dragging = false;
      if (isLux) ch.luxDragging = false;
      if (ch.pending) scheduleChannelFlush(ch, true);
      else if (!ch.inFlight) {
        setCardSyncing(ctx.light.key);
        syncSingleCard(ctx.light.key);
      }
    };
    input.onpointerdown = () => {
      const ch = sliderChannel(ctx.light.key, channel);
      ch.dragging = true;
      ch.lastDispatchedValue = undefined;
      if (isLux) ch.luxDragging = true;
      if (typeof window !== 'undefined' && window.addEventListener) {
        window.addEventListener('pointerup', endDrag, { once: true });
        window.addEventListener('pointercancel', endDrag, { once: true });
      }
    };
    input.onkeydown = () => {
      const ch = sliderChannel(ctx.light.key, channel);
      if (!ch.keyboard) ch.lastDispatchedValue = undefined;
      ch.keyboard = true;
    };
    const endKey = () => {
      const ch = sliderChannel(ctx.light.key, channel);
      if (!ch.keyboard) return;
      ch.keyboard = false;
      if (ch.pending) scheduleChannelFlush(ch, true);
    };
    input.onkeyup = endKey;
    input.onblur = () => {
      endKey();
      endDrag();
    };
  };
  const enqueueBrightness = (label, immediate) => {
    const key = ctx.light.key,
      value = +brightnessInput.value;
    queueSliderChange(
      key,
      'brightness',
      value,
      label,
      () =>
        api('/lights/' + encodeURIComponent(key) + '/brightness', { method: 'POST', body: JSON.stringify({ value }) }),
      immediate
    );
  };
  const enqueueKelvin = (immediate) => {
    const light = ctx.light,
      key = light.key,
      value = +kelvinInput.value,
      usesSimulation = value < light.capabilities.cct_min || value > light.capabilities.cct_max;
    if (usesSimulation) simulatedKelvin[key] = value;
    else delete simulatedKelvin[key];
    queueSliderChange(
      key,
      'kelvin',
      value,
      'Set ' + fixtureName(key) + ' ' + (usesSimulation ? 'simulated ' : '') + 'Kelvin',
      () =>
        api('/lights/' + encodeURIComponent(key) + '/' + (usesSimulation ? 'simulated-cct' : 'cct'), {
          method: 'POST',
          body: JSON.stringify({ kelvin: value }),
        }),
      immediate,
      usesSimulation
    );
  };
  bindDrag(brightnessInput, 'brightness', false);
  bindDrag(luxInput, 'brightness', true);
  bindDrag(kelvinInput, 'kelvin', false);
  brightnessInput.oninput = () => {
    updateControls('brightness');
    enqueueBrightness('Set ' + fixtureName(ctx.light.key) + ' brightness', false);
  };
  brightnessInput.onchange = () => {
    const ch = sliderChannel(ctx.light.key, 'brightness');
    ch.dragging = false;
    ch.luxDragging = false;
    updateControls('brightness');
    enqueueBrightness('Set ' + fixtureName(ctx.light.key) + ' brightness', true);
  };
  luxInput.oninput = () => {
    const value = brightnessFromLux(ctx.light, +kelvinInput.value, +luxInput.value);
    if (value !== null) {
      brightnessInput.value = String(value);
      brightnessOutput.value = value + '%';
    }
    updateControls('lux');
    enqueueBrightness('Set ' + fixtureName(ctx.light.key) + ' lux target', false);
  };
  luxInput.onchange = () => {
    const ch = sliderChannel(ctx.light.key, 'brightness');
    ch.dragging = false;
    ch.luxDragging = false;
    const value = brightnessFromLux(ctx.light, +kelvinInput.value, +luxInput.value);
    if (value !== null) {
      brightnessInput.value = String(value);
      brightnessOutput.value = value + '%';
    }
    updateControls('lux');
    enqueueBrightness('Set ' + fixtureName(ctx.light.key) + ' lux target', true);
  };
  kelvinInput.oninput = () => {
    updateControls('kelvin');
    enqueueKelvin(false);
  };
  kelvinInput.onchange = () => {
    sliderChannel(ctx.light.key, 'kelvin').dragging = false;
    updateControls('kelvin');
    enqueueKelvin(true);
  };
  powerBtn.onclick = async () => {
    if (ctx.powerBusy) return;
    const key = ctx.light.key,
      turningOn = !!ctx.state?.sleep,
      label = (turningOn ? 'Turn on ' : 'Turn off ') + fixtureName(key);
    ctx.powerBusy = true;
    powerBtn.disabled = true;
    try {
      await settleSliderWrites(key);
      const result = await api('/lights/' + encodeURIComponent(key) + '/' + (turningOn ? 'on' : 'off'), {
        method: 'POST',
        body: '{}',
      });
      log(label, result);
      applyManualHoldLocally(key);
      applyVerifiedLightState(key, result);
    } catch (error) {
      log('ERROR: ' + label, { error: error.message });
    } finally {
      ctx.powerBusy = false;
      syncSingleCard(key);
    }
  };
  followInput.onchange = async () => {
    if (ctx.overrideBusy) return;
    const key = ctx.light.key,
      follow = !!followInput.checked,
      minutes = follow ? 0 : 'never';
    const label = (follow ? 'Resume circadian for ' : 'Pause circadian for ') + fixtureName(key);
    ctx.overrideBusy = true;
    followInput.disabled = true;
    try {
      const result = await api('/overrides', { method: 'POST', body: JSON.stringify({ targets: [key], minutes }) });
      log(label, result);
      applyOverrideMap(result);
      if (follow) await applyCircadianNow(key);
    } catch (error) {
      log('ERROR: ' + label, { error: error.message });
    } finally {
      ctx.overrideBusy = false;
      syncCardCircadian(key);
    }
  };
  if (disconnectBtn) {
    disconnectBtn.onclick = async () => {
      if (ctx.connectBusy) return;
      const key = ctx.light.key,
        label = 'Disconnect ' + fixtureName(key);
      ctx.connectBusy = true;
      disconnectBtn.disabled = true;
      try {
        await settleSliderWrites(key);
        const result = await api('/lights/' + encodeURIComponent(key) + '/disconnect', {
          method: 'POST',
          body: '{}',
        });
        ctx.forceOffered = false;
        log(label, result);
        toast(label, 'ok', 'Marked away — skipped by circadian & polling');
        await refreshMetadata();
        await refreshStatus();
      } catch (error) {
        log('ERROR: ' + label, { error: error.message });
      } finally {
        ctx.connectBusy = false;
        syncSingleCard(key);
      }
    };
  }
  const runReconnect = async (force) => {
    if (ctx.connectBusy) return;
    const key = ctx.light.key,
      label = (force ? 'Force reconnect ' : 'Reconnect ') + fixtureName(key);
    ctx.connectBusy = true;
    if (reconnectBtn) {
      reconnectBtn.disabled = true;
      if (!force) reconnectBtn.textContent = 'Checking BLE…';
    }
    if (forceReconnectBtn) forceReconnectBtn.disabled = true;
    try {
      const result = await api('/lights/' + encodeURIComponent(key) + '/reconnect', {
        method: 'POST',
        timeoutMs: 25000,
        body: JSON.stringify(force ? { force: true } : {}),
      });
      ctx.forceOffered = false;
      log(label, result);
      toast(label, 'ok', force ? 'Reconnected (live BLE check skipped)' : 'Verified live over BLE');
      await refreshMetadata();
      if (result?.state) applyVerifiedLightState(key, result.state);
      await refreshStatus();
    } catch (error) {
      if (!force) ctx.forceOffered = true;
      log('ERROR: ' + label, { error: error.message });
    } finally {
      ctx.connectBusy = false;
      syncSingleCard(key);
    }
  };
  if (reconnectBtn) reconnectBtn.onclick = () => runReconnect(false);
  if (forceReconnectBtn) forceReconnectBtn.onclick = () => runReconnect(true);
  card._syncCircadian = () => {
    if (ctx.light.disconnected) return;
    const remaining = overrideRemainingMs(ctx.light.key),
      never = remaining >= OVERRIDE_NEVER,
      paused = remaining > 0,
      live = statusLive && status?.connected;
    if (!ctx.overrideBusy) followInput.checked = !paused;
    followInput.disabled = !live || ctx.overrideBusy;
    if (paused) {
      circadianWrap?.setAttribute?.('data-paused', 'true');
      followLabel.textContent = never
        ? 'Circadian — paused (no expiry)'
        : 'Circadian — paused ' + formatHold(remaining);
    } else {
      circadianWrap?.removeAttribute?.('data-paused');
      followLabel.textContent = circadian?.settings?.enabled === false ? 'Circadian (service off)' : 'Circadian';
    }
  };
  card._setSyncing = (brightnessSync, kelvinSync) => {
    const setAttr = (el, active) => {
      if (!el?.setAttribute) return;
      if (active) el.setAttribute('data-syncing', 'true');
      else el.removeAttribute?.('data-syncing');
    };
    setAttr(brightnessOutput, brightnessSync);
    setAttr(luxTargetOutput, brightnessSync);
    setAttr(kelvinOutput, kelvinSync);
  };
  card._sync = (light, state, fan) => {
    ctx.light = light;
    ctx.state = state;
    ctx.fan = fan;
    const away = !!light.disconnected;
    nameEl.textContent = fixtureName(light.key);
    metaEl.textContent = light.model + ' · ' + light.key;
    if (away) {
      card.setAttribute?.('data-disconnected', 'true');
      card.setAttribute?.('data-state', 'disconnected');
      paintSwatch(card, undefined, 3200, 0);
      summaryEl.className = 'off';
      summaryEl.textContent = 'AWAY · Disconnected';
      if (powerBtn) powerBtn.hidden = true;
      if (metricsEl) metricsEl.hidden = true;
      if (circadianWrap) circadianWrap.hidden = true;
      if (controlsWrap) controlsWrap.hidden = true;
      if (footerWrap) footerWrap.hidden = true;
      if (awayWrap) awayWrap.hidden = false;
      if (reconnectBtn) {
        reconnectBtn.disabled = ctx.connectBusy;
        reconnectBtn.textContent = ctx.connectBusy ? 'Checking BLE…' : 'Reconnect';
      }
      if (forceReconnectBtn) {
        forceReconnectBtn.hidden = !ctx.forceOffered;
        forceReconnectBtn.disabled = ctx.connectBusy;
      }
      return;
    }
    ctx.forceOffered = false;
    card.removeAttribute?.('data-disconnected');
    if (powerBtn) powerBtn.hidden = false;
    if (metricsEl) metricsEl.hidden = false;
    if (circadianWrap) circadianWrap.hidden = false;
    if (controlsWrap) controlsWrap.hidden = false;
    if (footerWrap) footerWrap.hidden = false;
    if (awayWrap) awayWrap.hidden = true;
    if (disconnectBtn) disconnectBtn.disabled = ctx.connectBusy;
    const brightness = state ? state.intensity / 10 : 0;
    const simulated =
      state?.mode === 'hsi' ? pickSimulated(status?.simulatedCct?.[light.key], simulatedKelvin[light.key]) : undefined;
    const kelvin =
      simulated ?? state?.cct ?? Math.max(light.capabilities.cct_min, Math.min(light.capabilities.cct_max, 3200));
    const temperature = simulated ? 'Simulated ' + simulated + 'K' : state?.mode === 'cct' ? kelvin + 'K' : 'HSI';
    const sliderMin = light.capabilities.hsi_support ? 1000 : light.capabilities.cct_min,
      sliderMax = light.capabilities.hsi_support ? 20000 : light.capabilities.cct_max;
    const details = state
      ? state.mode === 'cct'
        ? state.gm !== undefined
          ? 'G/M ' + state.gm
          : 'CCT'
        : state.mode === 'hsi'
          ? 'H ' + state.hue + '° S ' + state.sat + '%'
          : state.effect + ' · F' + state.frequency
      : 'No live readback';
    const fixtureLive = Boolean(statusLive && status?.connected && state);
    powerBtn.textContent = state?.sleep ? 'Turn on' : 'Turn off';
    card.setAttribute?.('data-state', state ? (state.sleep ? 'off' : 'on') : 'unknown');
    paintSwatch(card, state, kelvin, brightness);
    summaryEl.className = !state || state.sleep ? 'off' : 'on';
    summaryEl.textContent = state
      ? (state.sleep ? 'OFF' : 'ON') + ' · ' + brightness + '% · ' + temperature + ' · ' + details
      : statusLive && status?.connected
        ? 'Offline — no response'
        : 'No live readback';
    fanEl.textContent = fan
      ? ' · Fan ' +
        (fan.modeName ?? 'unknown') +
        ' · ' +
        (fan.speed ?? '—') +
        ' RPM · ' +
        (fan.temperature ?? '—') +
        '°'
      : state
        ? ' · Fan unknown'
        : '';
    kelvinInput.min = String(sliderMin);
    kelvinInput.max = String(sliderMax);
    kelvinInput.step = String(light.capabilities.cct_step);
    const editingBrightness = isChannelActive(light.key, 'brightness');
    const editingKelvin = isChannelActive(light.key, 'kelvin');
    if (!editingBrightness) brightnessInput.value = String(brightness);
    if (!editingKelvin) kelvinInput.value = String(kelvin);
    powerBtn.disabled = !fixtureLive || ctx.powerBusy;
    brightnessInput.disabled = !fixtureLive;
    kelvinInput.disabled = !fixtureLive;
    updateControls(editingBrightness ? 'lux-preserve' : 'sync');
    if (!editingBrightness && !editingKelvin) {
      const lux =
        status?.estimatedLux?.[light.key] ?? cardLux(light, state, kelvin, brightness, simulated !== undefined);
      luxOutput.textContent = luxLabel(lux);
    }
    card._setSyncing(editingBrightness, editingKelvin);
    card._syncCircadian();
  };
  return card;
}
function syncSingleCard(key) {
  const light = health?.lights?.find((item) => item.key === key);
  const card = cardNodes.get(key);
  if (!light || !card) return;
  card._sync(light, status?.lighting?.[key], status?.fans?.[key]);
}
function renderCircadianTargetsTable() {
  const tbody = $('circadian-targets-body');
  if (!tbody) return;
  const lights = health?.lights || [];
  const rawTarget = circadian?.current || circadian?.service?.lastTarget;
  if (!lights.length || !rawTarget) {
    tbody.innerHTML = '<tr><td colspan="7" class="muted-cell">Waiting for circadian data…</td></tr>';
    return;
  }
  const s = circadian?.settings || {};
  const meta = $('targets-table-meta');
  if (meta) {
    meta.textContent =
      'Schedule target ' +
      Math.round(rawTarget.cct) +
      'K · ' +
      rawTarget.intensity +
      '% (' +
      (circadian?.current?.curve || s.curve || 'cie-daylight') +
      ')';
  }
  const rows = fixtureOrder()
    .map((key) => lightByKey(key))
    .filter(Boolean)
    .map((light) => {
      const caps = light.capabilities;
      const capPct = s.circadianMaxByLight?.[light.key] ?? 100;
      if (light.disconnected) {
        return (
          '<tr>' +
          '<td><strong>' +
          esc(fixtureName(light.key)) +
          '</strong> <span class="cell-pct">' +
          esc(light.model) +
          '</span></td>' +
          '<td>' +
          caps.cct_min +
          '–' +
          caps.cct_max +
          'K</td>' +
          '<td>' +
          capPct +
          '%</td>' +
          '<td><span class="mode-badge warn">Disconnected (away)</span></td>' +
          '<td class="cell-pct">—</td>' +
          '<td class="cell-pct">—</td>' +
          '<td class="cell-pct">—</td>' +
          '</tr>'
        );
      }
      const state = status?.lighting?.[light.key];
      const remaining = overrideRemainingMs(light.key);
      let statusHtml = '<span class="mode-badge good">Following</span>';
      if (remaining >= OVERRIDE_NEVER) {
        statusHtml = '<span class="mode-badge warn">Paused (no expiry)</span>';
      } else if (remaining > 0) {
        statusHtml = '<span class="mode-badge warn">Paused ' + esc(formatHold(remaining)) + '</span>';
      } else if (state?.sleep) {
        statusHtml = '<span class="mode-badge">Off / sleeping</span>';
      } else if (s.enabled === false) {
        statusHtml = '<span class="mode-badge">Service off</span>';
      }

      const target = circadianTargetForLight(light);
      const kelvin = target ? Math.round(target.kelvin) : Math.round(rawTarget.cct);
      const brightness = target ? Math.round(target.brightness * 10) / 10 : rawTarget.intensity;
      let cctBadge = '';
      let autoSleep = false;
      if (kelvin < caps.cct_min) {
        if (caps.hsi_support) {
          cctBadge = '<span class="mode-badge sim">Simulated HSI</span>';
        } else {
          cctBadge = '<span class="mode-badge warn">Auto-sleep</span>';
          autoSleep = true;
        }
      } else if (kelvin > caps.cct_max) {
        cctBadge = caps.hsi_support
          ? '<span class="mode-badge sim">Simulated HSI</span>'
          : '<span class="mode-badge">Clamped</span>';
      }
      const effKelvin = !caps.hsi_support && kelvin > caps.cct_max ? caps.cct_max : kelvin;
      const lux = autoSleep
        ? 0
        : cardLux(light, { sleep: false, mode: 'cct' }, effKelvin, brightness, caps.hsi_support);
      const dotColor = kelvinRgb(effKelvin);
      return (
        '<tr>' +
        '<td><strong>' +
        esc(fixtureName(light.key)) +
        '</strong> <span class="cell-pct">' +
        esc(light.model) +
        '</span></td>' +
        '<td>' +
        caps.cct_min +
        '–' +
        caps.cct_max +
        'K</td>' +
        '<td>' +
        capPct +
        '%</td>' +
        '<td>' +
        statusHtml +
        '</td>' +
        '<td><span class="cct-dot" style="background:' +
        dotColor +
        ';color:' +
        dotColor +
        '"></span>' +
        effKelvin +
        'K' +
        cctBadge +
        '</td>' +
        '<td>' +
        (autoSleep ? '0%' : brightness + '%') +
        '</td>' +
        '<td>' +
        (lux === null ? '—' : lux.toLocaleString() + ' lx') +
        '</td>' +
        '</tr>'
      );
    });
  tbody.innerHTML = rows.join('');
}

let circadianTable = null,
  circadianTableLoading = false;

function localIsoDate(date = new Date()) {
  const y = date.getFullYear();
  const m = String(date.getMonth() + 1).padStart(2, '0');
  const d = String(date.getDate()).padStart(2, '0');
  return y + '-' + m + '-' + d;
}

function circadianTableQuery() {
  const params = new URLSearchParams();
  const dateInput = $('table-date')?.value?.trim();
  if (dateInput) params.set('date', dateInput);
  const interval = $('table-interval')?.value || '30';
  params.set('interval', interval);
  const curvesVal = $('table-curves')?.value || 'all';
  params.set(
    'curves',
    curvesVal === 'active' ? circadian?.settings?.curve || circadian?.current?.curve || 'cie-daylight' : curvesVal
  );
  const weatherVal = $('table-weather')?.value || 'configured';
  if (weatherVal === 'clear') {
    params.set('weather', '0');
  } else if (weatherVal === 'cloudy50') {
    params.set('cloudCover', '0.5');
    params.set('precipitation', 'none');
  } else if (weatherVal === 'overcast') {
    params.set('cloudCover', '1');
    params.set('precipitation', 'none');
  } else if (weatherVal === 'rain') {
    params.set('cloudCover', '0.9');
    params.set('precipitation', 'rain');
  } else if (weatherVal === 'snow') {
    params.set('cloudCover', '0.9');
    params.set('precipitation', 'snow');
  }
  return params;
}

function renderCircadianTable(table) {
  const meta = $('circadian-table-meta');
  const sunGrid = $('sun-times-grid');
  const head = $('circadian-table-head');
  const body = $('circadian-table-body');
  if (!head || !body || !sunGrid) return;
  if (!table) {
    body.innerHTML = '<tr><td class="muted-cell">Schedule table unavailable.</td></tr>';
    return;
  }
  if (meta) {
    const weatherText =
      table.weather?.mode === 'simulated'
        ? 'Simulated ' +
          Math.round((table.weather.cloudCover ?? 0) * 100) +
          '% cloud' +
          (table.weather.precipitation && table.weather.precipitation !== 'none'
            ? ' · ' + table.weather.precipitation
            : '')
        : table.weather?.mode === 'live'
          ? 'Live weather (' + Math.round((table.weather.cloudCover ?? 0) * 100) + '% cloud)'
          : 'Clear sky';
    meta.textContent =
      (table.location?.label ? table.location.label + ' · ' : '') +
      table.date +
      ' · every ' +
      table.intervalMinutes +
      'm · ' +
      weatherText;
  }
  if ($('table-date') && !$('table-date').value && table.date) {
    $('table-date').value = table.date;
  }

  // Astronomical sun times strip
  sunGrid.innerHTML = (table.sunTimes || [])
    .map((item) => {
      const clock = new Date(item.time).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
      return (
        '<div class="sun-pill" data-cat="' +
        esc(item.category || 'other') +
        '" title="' +
        esc(item.label) +
        ' (' +
        esc(item.time) +
        ')">' +
        '<span class="sun-code">' +
        esc(item.code) +
        '</span>' +
        '<span class="sun-name">' +
        esc(item.label) +
        '</span>' +
        '<strong>' +
        esc(clock) +
        '</strong>' +
        '</div>'
      );
    })
    .join('');

  const curves = table.curves || [];
  const activeId = table.activeCurve || circadian?.settings?.curve;
  head.innerHTML =
    '<tr><th>Time</th>' +
    curves
      .map(
        (c) =>
          '<th class="' +
          (c.id === activeId ? 'active-col' : '') +
          '" title="' +
          esc(c.label + ' (' + c.id + ')') +
          '">' +
          esc(c.shortName) +
          (c.id === activeId ? ' ★' : '') +
          '</th>'
      )
      .join('') +
    '</tr>';

  const rows = table.rows || [];
  const today = localIsoDate();
  const nowMs = Date.now();
  let closestIdx = -1;
  if (table.date === today && rows.length) {
    let bestDiff = Number.POSITIVE_INFINITY;
    rows.forEach((row, idx) => {
      const diff = Math.abs(Date.parse(row.time) - nowMs);
      if (diff < bestDiff) {
        bestDiff = diff;
        closestIdx = idx;
      }
    });
  }

  body.innerHTML = rows
    .map((row, idx) => {
      const clock = new Date(row.time).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
      const classes = [];
      if (row.isSpecial) classes.push('special-row');
      if (idx === closestIdx) classes.push('now-row');
      const badge = row.eventCode
        ? '<span class="ev-badge" data-cat="' +
          esc(row.eventCategory || 'other') +
          '" title="' +
          esc(row.eventLabel || '') +
          '">' +
          esc(row.eventCode) +
          '</span>'
        : '';
      const nowBadge = idx === closestIdx ? '<span class="now-badge">NOW</span>' : '';
      const cells = curves
        .map((c) => {
          const val = row.values?.[c.id];
          if (!val) return '<td class="' + (c.id === activeId ? 'active-col' : '') + '">—</td>';
          const dot = kelvinRgb(val.cct);
          const pct = Math.round(val.intensity);
          const appPct = Math.round(val.appliedIntensity ?? val.intensity);
          const capped = appPct !== pct;
          const tip =
            c.label +
            ': ' +
            val.cct +
            'K · Natural ' +
            val.intensity +
            '%' +
            (capped ? ' (service applies ' + val.appliedIntensity + '%)' : '') +
            (val.lightOutput !== undefined ? ' · ' + Math.round(val.lightOutput).toLocaleString() + ' lx' : '');
          return (
            '<td class="' +
            (c.id === activeId ? 'active-col' : '') +
            '" title="' +
            esc(tip) +
            '"><span class="cct-dot" style="background:' +
            dot +
            ';color:' +
            dot +
            '"></span>' +
            val.cct +
            'K <span class="cell-pct">' +
            pct +
            '%</span>' +
            (capped ? ' <span class="cell-cap">→' + appPct + '%</span>' : '') +
            '</td>'
          );
        })
        .join('');
      return (
        '<tr class="' +
        classes.join(' ') +
        '"' +
        (row.eventCategory ? ' data-cat="' + esc(row.eventCategory) + '"' : '') +
        '><td>' +
        esc(clock) +
        badge +
        nowBadge +
        '</td>' +
        cells +
        '</tr>'
      );
    })
    .join('');
}

async function refreshCircadianTable() {
  if (!browserUi() || circadianTableLoading) return;
  circadianTableLoading = true;
  const loadBtn = $('table-load');
  if (loadBtn) loadBtn.disabled = true;
  try {
    const query = circadianTableQuery().toString();
    circadianTable = await api('/dashboard/circadian/table' + (query ? '?' + query : ''), { timeoutMs: 12000 });
    renderCircadianTable(circadianTable);
  } catch (error) {
    const body = $('circadian-table-body');
    if (body) body.innerHTML = '<tr><td class="muted-cell">' + esc(error.message) + '</td></tr>';
    log('Circadian table failed', { error: error.message });
  } finally {
    circadianTableLoading = false;
    if (loadBtn) loadBtn.disabled = false;
  }
}

function exportCircadianTableCsv() {
  if (!circadianTable?.rows?.length) {
    toast('Load a schedule table first', 'warn');
    return;
  }
  const curves = circadianTable.curves || [];
  const header = ['DateTime', 'Event'];
  for (const c of curves) header.push(c.id + '_CCT', c.id + '_Intensity', c.id + '_AppliedIntensity', c.id + '_Lux');
  const lines = [header.join(',')];
  for (const row of circadianTable.rows) {
    const cols = [row.time, row.eventLabel || ''];
    for (const c of curves) {
      const v = row.values?.[c.id];
      cols.push(
        v ? String(v.cct) : '',
        v ? String(v.intensity) : '',
        v ? String(v.appliedIntensity) : '',
        v?.lightOutput !== undefined ? String(v.lightOutput) : ''
      );
    }
    lines.push(cols.join(','));
  }
  const blob = new Blob([lines.join('\n') + '\n'], { type: 'text/csv;charset=utf-8' });
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = 'amaran-schedule-' + (circadianTable.date || localIsoDate()) + '.csv';
  document.body.append(a);
  a.click();
  a.remove();
  URL.revokeObjectURL(url);
}

function renderFixturesInfoTable() {
  const tbody = $('fixtures-info-body');
  if (!tbody) return;
  const lights = fixtureOrder()
    .map((key) => lightByKey(key))
    .filter(Boolean);
  if (!lights.length) {
    tbody.innerHTML = '<tr><td colspan="8" class="muted-cell">No configured fixtures.</td></tr>';
    return;
  }
  const formatCurve = (cal) => {
    if (typeof cal === 'number') return cal.toLocaleString() + ' lx (constant)';
    if (!cal || typeof cal !== 'object') return '—';
    return Object.entries(cal)
      .map(([k, v]) => [+k, +v])
      .filter(([k, v]) => Number.isFinite(k) && Number.isFinite(v))
      .sort((a, b) => a[0] - b[0])
      .map(([k, v]) => k + 'K: ' + Math.round(v).toLocaleString() + ' lx')
      .join(' · ');
  };
  tbody.innerHTML = lights
    .map((light) => {
      const caps = light.capabilities || {};
      const yes = (v) => (v ? '<span class="mode-badge good">Yes</span>' : '<span class="mode-badge">No</span>');
      const addr = light.address !== undefined ? '0x' + Number(light.address).toString(16).padStart(4, '0') : '—';
      return (
        '<tr>' +
        '<td><strong>' +
        esc(fixtureName(light.key)) +
        '</strong> <span class="cell-pct">(' +
        esc(light.key) +
        ')</span>' +
        (light.disconnected ? ' <span class="mode-badge warn">Away</span>' : '') +
        '</td>' +
        '<td>' +
        esc(light.model || '—') +
        '</td>' +
        '<td>' +
        esc(addr) +
        '</td>' +
        '<td>' +
        (caps.cct_min ?? '—') +
        '–' +
        (caps.cct_max ?? '—') +
        'K</td>' +
        '<td>' +
        yes(caps.hsi_support) +
        '</td>' +
        '<td>' +
        (caps.gm_support
          ? '<span class="mode-badge good">' + caps.gm_min + '…+' + caps.gm_max + '</span>'
          : yes(false)) +
        '</td>' +
        '<td>' +
        (caps.effects?.length || 0) +
        '</td>' +
        '<td class="cell-pct">' +
        esc(formatCurve(light.luxCalibration)) +
        '</td>' +
        '</tr>'
      );
    })
    .join('');
}

function renderStatus() {
  const root = $('fixture-cards');
  const lights = health?.lights || [];
  const wanted = lights.map((light) => light.key);
  const current = [...root.children].map((node) => node.getAttribute?.('data-card-key'));
  const sameOrder = wanted.length === current.length && wanted.every((key, index) => key === current[index]);
  if (!sameOrder) {
    for (const key of [...cardNodes.keys()]) if (!wanted.includes(key)) cardNodes.delete(key);
    root.textContent = '';
    for (const light of lights) {
      let card = cardNodes.get(light.key);
      if (!card) {
        card = createFixtureCard(light);
        cardNodes.set(light.key, card);
      }
      root.append(card);
    }
  }
  for (const light of lights) {
    const card = cardNodes.get(light.key);
    card?._sync(light, status?.lighting?.[light.key], status?.fans?.[light.key]);
  }
  $('updated').textContent = status ? 'Updated ' + new Date(status.updatedAt).toLocaleTimeString() : 'No cached state';
  markSelectedCards();
  renderCircadianTargetsTable();
  renderFixturesInfoTable();
}
let circadianMaxSaves = 0;
function renderCircadianMaxControls() {
  if (!circadian?.settings) return;
  const cards = $('fixture-cards').children;
  for (const [index, light] of (health?.lights || []).entries()) {
    const card = cards[index];
    if (!card) continue;
    let input = card.querySelector('[data-card-circadian-max]');
    if (!input) {
      const label = document.createElement('label');
      label.textContent = 'Circadian service max %';
      label.title =
        'Caps auto-cct brightness only. The global service maximum still applies; manual controls are not limited. Saved changes apply on the next service run.';
      input = document.createElement('input');
      input.setAttribute('data-card-circadian-max', '');
      input.type = 'number';
      input.min = '0';
      input.max = '100';
      input.step = '1';
      label.append(input);
      card.querySelector('.card-controls').append(label);
      input.onchange = async () => {
        if (input.value === '' || !input.checkValidity()) {
          log('ERROR: Circadian service max', { error: 'Enter a whole percentage between 0 and 100' });
          return;
        }
        input.disabled = true;
        circadianMaxSaves++;
        try {
          const limits = { [light.key]: +input.value };
          circadian = await api('/dashboard/circadian/settings', {
            method: 'POST',
            body: JSON.stringify({ circadianMaxByLight: limits }),
          });
          log('Saved ' + fixtureName(light.key) + ' circadian service max', limits);
          renderCircadian();
        } catch (error) {
          log('ERROR: Save circadian service max', { error: error.message });
        } finally {
          circadianMaxSaves--;
          input.disabled = false;
          input.value = String(circadian.settings.circadianMaxByLight?.[light.key] ?? 100);
        }
      };
    }
    if (document.activeElement !== input && !input.disabled)
      input.value = String(circadian.settings.circadianMaxByLight?.[light.key] ?? 100);
  }
}
function renderConnection() {
  const allAway = !!(health?.lights?.length && health.lights.every((light) => light.disconnected));
  const live = statusLive && status?.connected;
  const state = health?.connection?.state;
  const connectedCount = connectedOrder().length;
  const answered = Object.keys(status?.lighting || {}).length;
  $('connection').textContent = allAway
    ? 'All lights away'
    : live
      ? connectedCount && answered < connectedCount
        ? 'Connected (' + answered + '/' + connectedCount + ' lights)'
        : 'Connected'
      : state === 'connecting'
        ? 'Reconnecting'
        : state === 'recovering'
          ? 'Recovering Bluetooth'
          : 'Offline — waiting for lights';
  $('connection-dot').style.background = live ? '#79f2a7' : '#ffbb55';
  $('updated').textContent = status
    ? (live ? 'Updated ' : 'Last known ') + new Date(status.updatedAt).toLocaleTimeString()
    : 'No fixture readback yet';
  for (const card of $('fixture-cards').children) {
    if (card.getAttribute?.('data-disconnected') === 'true') continue;
    const key = card.getAttribute?.('data-card-key');
    const cardLive = Boolean(live && key && status?.lighting?.[key]);
    const value = card.querySelector('p.on,p.off');
    if (value && !live)
      value.textContent = status
        ? 'Last known: ' + value.textContent.replace(/^Last known: /, '')
        : 'Unavailable — no readback';
    for (const control of card.querySelectorAll('button,input'))
      if (
        !cardLive &&
        !control.hasAttribute('data-card-circadian-max') &&
        !control.hasAttribute('data-card-disconnect') &&
        !control.hasAttribute('data-card-reconnect') &&
        !control.hasAttribute('data-card-force-reconnect')
      )
        control.disabled = true;
  }
  if (!live && $('circadian-applied').textContent.startsWith('Applied '))
    $('circadian-applied').textContent = 'Last known · ' + $('circadian-applied').textContent;
  renderCircadianMaxControls();
}
function mergePolledStatus(next, pollStartRevisions) {
  if (!status) return next;
  const merged = {
    ...next,
    lighting: { ...next.lighting },
    fans: { ...next.fans },
    simulatedCct: { ...next.simulatedCct },
    estimatedLux: { ...next.estimatedLux },
  };
  for (const light of health?.lights || []) {
    const key = light.key;
    if ((lightRevision[key] || 0) !== (pollStartRevisions[key] || 0) || isLightEditing(key)) {
      if (status.lighting?.[key] !== undefined) merged.lighting[key] = status.lighting[key];
      if (status.simulatedCct?.[key] !== undefined) merged.simulatedCct[key] = status.simulatedCct[key];
      if (status.estimatedLux?.[key] !== undefined) merged.estimatedLux[key] = status.estimatedLux[key];
    }
  }
  return merged;
}
async function refreshStatus(withOverrides = true) {
  if (statusRefreshing) return;
  statusRefreshing = true;
  const pollStartRevisions = { ...lightRevision };
  try {
    const next = await api('/dashboard/status', { timeoutMs: 8000 });
    status = mergePolledStatus(next, pollStartRevisions);
    statusLive = status.connected;
    renderStatus();
    if (withOverrides) void refreshOverrides();
  } catch (error) {
    if (!hasActiveSliders()) statusLive = false;
    log('Status refresh failed', { error: error.message });
  } finally {
    statusRefreshing = false;
    renderConnection();
  }
}
async function refreshCircadian() {
  if (circadianRefreshing) return;
  circadianRefreshing = true;
  try {
    circadian = await api('/dashboard/circadian', { timeoutMs: 8000 });
    renderCircadian();
    for (const key of cardNodes.keys()) syncCardCircadian(key);
    renderConnection();
  } catch (error) {
    $('circadian-active').textContent = 'Unavailable';
    statusClass($('circadian-active'), 'bad');
    $('circadian-bounds').textContent = error.message;
    log('Circadian refresh failed', { error: error.message });
  } finally {
    circadianRefreshing = false;
  }
}
const circadianSettingIds = [
  'enabled',
  'curve',
  'weather',
  'interval',
  'cct-min',
  'cct-max',
  'extend-below',
  'extend-above',
  'intensity-min',
  'intensity-max',
  'latitude',
  'longitude',
  'override-minutes',
  'override-never',
];
for (const id of circadianSettingIds)
  $('circadian-setting-' + id).onchange = () => {
    if (id === 'override-never')
      $('circadian-setting-override-minutes').disabled = $('circadian-setting-override-never').checked;
    circadianSettingsDirty = true;
    $('circadian-settings-state').textContent = 'Unsaved changes';
  };
$('circadian-save-settings').onclick = async () => {
  try {
    const nullableNumber = (id) => ($(id).value === '' ? null : +$(id).value);
    const body = {
      enabled: $('circadian-setting-enabled').checked,
      curve: $('circadian-setting-curve').value,
      weather: $('circadian-setting-weather').checked,
      intervalSeconds: +$('circadian-setting-interval').value,
      cctMin: +$('circadian-setting-cct-min').value,
      cctMax: +$('circadian-setting-cct-max').value,
      extendCctBelowNative: $('circadian-setting-extend-below').checked,
      extendCctAboveNative: $('circadian-setting-extend-above').checked,
      intensityMin: +$('circadian-setting-intensity-min').value,
      intensityMax: +$('circadian-setting-intensity-max').value,
      latitude: nullableNumber('circadian-setting-latitude'),
      longitude: nullableNumber('circadian-setting-longitude'),
      manualOverrideMinutes: $('circadian-setting-override-never').checked
        ? null
        : +$('circadian-setting-override-minutes').value,
    };
    circadian = await api('/dashboard/circadian/settings', { method: 'POST', body: JSON.stringify(body) });
    circadianSettingsDirty = false;
    $('circadian-settings-state').textContent = 'Saved';
    renderCircadian();
    void refreshCircadianTable();
    log('Saved circadian settings', body);
  } catch (error) {
    $('circadian-settings-state').textContent = 'Save failed';
    log('ERROR: Save circadian settings', { error: error.message });
  }
};
function rebuildTargets() {
  const order = fixtureOrder(),
    connected = connectedOrder();
  if (selection && order.length) for (const key of [...selection]) if (!connected.includes(key)) selection.delete(key);
  const keys = targetKeys(),
    all = selected() === 'all';
  $('selection').innerHTML =
    '<button type="button" data-select="*" aria-pressed="' +
    all +
    '"' +
    (!connected.length ? ' disabled' : '') +
    '>All lights</button>' +
    order
      .map((key) => {
        const away = !!lightByKey(key)?.disconnected;
        return (
          '<button type="button" data-select="' +
          esc(key) +
          '" aria-pressed="' +
          (!away && !all && keys.includes(key)) +
          '"' +
          (away ? ' disabled data-disconnected="true"' : '') +
          '>' +
          esc(fixtureName(key)) +
          (away ? ' (away)' : '') +
          '</button>'
        );
      })
      .join('') +
    (health?.groups || [])
      .map(
        (group) =>
          '<button type="button" data-select-group="' + esc(group.id) + '">Group: ' + esc(group.name) + '</button>'
      )
      .join('');
  $('selection-summary').textContent = !connected.length
    ? 'All lights are marked away — reconnect a light to control it'
    : !keys.length
      ? 'No lights selected — pick at least one'
      : all
        ? 'Controls apply to all ' +
          keys.length +
          ' connected light' +
          (keys.length === 1 ? '' : 's') +
          (order.length > connected.length ? ' (' + (order.length - connected.length) + ' away)' : '')
        : 'Controls apply to ' + keys.map(fixtureName).join(', ');
  markSelectedCards();
}
function markSelectedCards() {
  const keys = targetKeys(),
    all = selected() === 'all';
  for (const [key, card] of cardNodes) card.setAttribute?.('data-selected', String(!all && keys.includes(key)));
  renderCapabilities();
}
function renderCapabilities() {
  if (!browserUi()) return;
  const lights = targetKeys().map(lightByKey).filter(Boolean),
    names = (list) => list.map((light) => fixtureName(light.key)).join(', '),
    split = (test) => [lights.filter(test), lights.filter((light) => !test(light))],
    note = (id, text, level = 'info') => {
      $(id).textContent = text;
      $(id).dataset.level = level;
      $(id).hidden = !text;
    };
  const show = (selector, visible) => {
    for (const node of document.querySelectorAll(selector)) node.hidden = !visible;
  };
  if (!lights.length) {
    for (const id of ['cct-note', 'hsi-note', 'effect-note', 'fan-note']) note(id, '');
    return;
  }
  const [hsiYes, hsiNo] = split((light) => light.capabilities.hsi_support),
    [gmYes, gmNo] = split((light) => light.capabilities.gm_support),
    range = (light) => light.capabilities.cct_min + '–' + light.capabilities.cct_max + 'K',
    ranges = [...new Set(lights.map(range))];
  const low = Math.min(...lights.map((light) => light.capabilities.cct_min)),
    high = Math.max(...lights.map((light) => light.capabilities.cct_max));
  $('kelvin-range').min = low;
  $('kelvin-range').max = high;
  $('kelvin').min = hsiYes.length ? 1000 : low;
  $('kelvin').max = hsiYes.length ? 20000 : high;
  syncRangeCss($('kelvin-range'));
  note(
    'cct-note',
    [
      ranges.length > 1
        ? ranges.map((text) => text + ': ' + names(lights.filter((light) => range(light) === text))).join(' · ') +
          ". Outside a light's range: " +
          (hsiYes.length
            ? hsiNo.length
              ? 'simulated on colour lights, clamped on the rest.'
              : 'simulated.'
            : 'clamped.')
        : 'Range ' +
          ranges[0] +
          (hsiYes.length
            ? '; beyond it ' + (hsiNo.length ? names(hsiYes) + ' simulate the colour.' : 'the colour is simulated.')
            : '.'),
      gmYes.length && gmNo.length
        ? 'G/M: ' + names(gmYes) + ' only.'
        : gmYes.length
          ? ''
          : 'G/M is not supported by the selected lights.',
    ]
      .filter(Boolean)
      .join(' ')
  );
  show('[data-cap-gm]', gmYes.length > 0);
  note(
    'hsi-note',
    !hsiYes.length
      ? 'None of the selected lights support colour.'
      : hsiNo.length
        ? 'Applies to ' + names(hsiYes) + '; skips ' + names(hsiNo) + ' (no colour).'
        : '',
    hsiYes.length ? 'warn' : 'error'
  );
  const effect = $('effect').value,
    [effectYes, effectNo] = split((light) => light.capabilities.effects?.includes(effect));
  for (const option of $('effect').options) {
    const count = lights.filter((light) => light.capabilities.effects?.includes(option.value)).length;
    option.textContent = option.value + (count < lights.length ? ' (' + count + '/' + lights.length + ' lights)' : '');
  }
  const tintAvailable = EFFECT_COLOR.includes(effect) && effectYes.some((light) => light.capabilities.hsi_support),
    colour = tintAvailable && $('effect-tint').value === 'color',
    whiteUsers = effectYes.filter((light) => !colour || !light.capabilities.hsi_support);
  show('[data-effect-field="tint"]', tintAvailable);
  show('[data-effect-field="speed"]', EFFECT_SPEED.includes(effect));
  show('[data-effect-field="palette"]', EFFECT_PALETTE.includes(effect));
  show('[data-effect-field="kelvin"]', EFFECT_TINT.includes(effect) && whiteUsers.length > 0);
  show(
    '[data-effect-field="gm"]',
    EFFECT_TINT.includes(effect) && whiteUsers.some((light) => light.capabilities.gm_support)
  );
  show('[data-effect-field="hue"]', colour);
  show('[data-effect-field="saturation"]', colour || effect === 'party-lights');
  const colourFallback = colour ? effectYes.filter((light) => !light.capabilities.hsi_support) : [];
  note(
    'effect-note',
    [
      !effectYes.length
        ? 'No selected light supports ' + effect + '.'
        : effectNo.length
          ? names(effectNo) + " can't run " + effect + ' and will be skipped.'
          : '',
      colourFallback.length ? names(colourFallback) + ' will use the white tint (no colour).' : '',
    ]
      .filter(Boolean)
      .join(' '),
    effectYes.length ? 'warn' : 'error'
  );
  const mode = $('fan-mode').value,
    fanOk = (light) =>
      light.capabilities.fan_support !== false && status?.fans?.[light.key]?.supported?.[mode] !== false,
    [fanYes, fanNo] = split(fanOk);
  for (const option of $('fan-mode').options) {
    const count = lights.filter(
      (light) =>
        light.capabilities.fan_support !== false && status?.fans?.[light.key]?.supported?.[option.value] !== false
    ).length;
    option.textContent = option.value + (count < lights.length ? ' (' + count + '/' + lights.length + ' lights)' : '');
  }
  show('[data-fan-rpm]', mode === 'manual');
  note(
    'fan-note',
    !fanYes.length
      ? 'No selected light has a ' + mode + ' fan mode.'
      : fanNo.length
        ? 'Skips ' + names(fanNo) + ' (no ' + mode + ' mode).'
        : '',
    fanYes.length ? 'warn' : 'error'
  );
}
function setSelection(next) {
  const connected = connectedOrder();
  if (next) next = new Set([...next].filter((key) => connected.includes(key)));
  selection = next && next.size < connected.length ? next : null;
  try {
    localStorage.setItem(SELECTION_KEY, JSON.stringify(selection ? [...selection] : null));
  } catch {}
  rebuildTargets();
}
function toggleSelected(key) {
  if (lightByKey(key)?.disconnected) return;
  if (!selection || selected() === 'all') return setSelection(new Set([key]));
  const next = new Set(selection);
  if (next.has(key)) next.delete(key);
  else next.add(key);
  setSelection(next);
}
$('selection').onclick = (event) => {
  const button = event.target?.closest?.('button');
  if (!button) return;
  if (button.dataset.select === '*') setSelection(null);
  else if (button.dataset.select) toggleSelected(button.dataset.select);
  else if (button.dataset.selectGroup)
    setSelection(
      new Set((health?.groups || []).find((group) => group.id === button.dataset.selectGroup)?.members || [])
    );
};
$('fixture-cards').onclick = (event) => {
  const head = event.target?.closest?.('[data-card-swatch],.card-title');
  const card = head?.closest?.('[data-card-key]');
  if (card) toggleSelected(card.getAttribute('data-card-key'));
};
async function refreshMetadata() {
  if (metadataRefreshing) return;
  metadataRefreshing = true;
  try {
    health = await api('/health', { timeoutMs: 3000 });
    if (!health.connected) statusLive = false;
    rebuildTargets();
    renderStatus();
    renderConnection();
  } finally {
    metadataRefreshing = false;
  }
}
function isPageHidden() {
  return typeof document !== 'undefined' && document.hidden === true;
}
function isCircadianView() {
  return typeof document !== 'undefined' && document.documentElement?.dataset?.view === 'circadian';
}
function baseRefreshSeconds() {
  return Math.max(1, Number(settings?.refreshSeconds) || 10);
}
function desiredPollIntervalMs() {
  const base = baseRefreshSeconds();
  return (sseConnected ? Math.max(base, SSE_RECONCILE_SECONDS) : base) * 1000;
}
function stopPolling() {
  if (pollTimer !== null) {
    if (typeof clearInterval === 'function') clearInterval(pollTimer);
    pollTimer = null;
    pollIntervalCurrentMs = 0;
  }
}
function cancelSseSuspend() {
  if (sseSuspendTimer !== null) {
    if (typeof clearTimeout === 'function') clearTimeout(sseSuspendTimer);
    sseSuspendTimer = null;
  }
}
function runPollTick() {
  if (authRequired || isPageHidden()) return;
  refreshMetadata().catch((error) => log('Metadata refresh failed', { error: error.message }));
  if (sseConnected) {
    if (isCircadianView()) void refreshCircadian();
    else circadianDirty = true;
    return;
  }
  if (!hasActiveSliders()) void refreshStatus();
  if (!browserUi() || isCircadianView()) void refreshCircadian();
  else circadianDirty = true;
  void refreshOverrides();
}
function syncPolling(forceRestart = false) {
  if (authRequired || isPageHidden() || !settings) {
    stopPolling();
    return;
  }
  const nextMs = desiredPollIntervalMs();
  if (!forceRestart && pollTimer !== null && pollIntervalCurrentMs === nextMs) return;
  stopPolling();
  pollIntervalCurrentMs = nextMs;
  pollTimer = setInterval(runPollTick, nextMs);
}
function handleVisibilityChange() {
  if (isPageHidden()) {
    stopPolling();
    if (eventStream && sseSuspendTimer === null && typeof setTimeout === 'function') {
      sseSuspendTimer = setTimeout(() => {
        sseSuspendTimer = null;
        if (isPageHidden()) closeEventStream();
      }, SSE_SUSPEND_GRACE_MS);
    }
    return;
  }
  cancelSseSuspend();
  if (authRequired || !settings) return;
  if (!eventStream) connectEventStream();
  syncPolling(true);
  refreshMetadata().catch((error) => log('Metadata refresh failed', { error: error.message }));
  if (!hasActiveSliders()) void refreshStatus(false);
  void refreshOverrides();
  if (isCircadianView() || circadianDirty) {
    circadianDirty = false;
    void refreshCircadian();
  }
}
function closeEventStream() {
  if (eventStream) {
    try {
      eventStream.close();
    } catch {}
    eventStream = null;
  }
  sseConnected = false;
}
function connectEventStream() {
  if (typeof EventSource === 'undefined' || !browserUi() || authRequired || isPageHidden()) return;
  cancelSseSuspend();
  closeEventStream();
  try {
    const stream = new EventSource('/events');
    eventStream = stream;
    stream.onopen = () => {
      if (eventStream !== stream) return;
      sseConnected = true;
      syncPolling();
    };
    stream.addEventListener('status', (event) => {
      try {
        const next = JSON.parse(event.data);
        const startRevisions = { ...lightRevision };
        status = mergePolledStatus(next, startRevisions);
        statusLive = !!status.connected;
        renderStatus();
        renderConnection();
      } catch {}
    });
    stream.addEventListener('changed', (event) => {
      try {
        const payload = JSON.parse(event.data);
        if (payload.topic === 'circadian') {
          if (!browserUi() || isCircadianView()) void refreshCircadian();
          else circadianDirty = true;
        } else if (payload.topic === 'overrides') void refreshOverrides();
        else if (payload.topic === 'metadata') void refreshMetadata();
        else if (!hasActiveSliders()) void refreshStatus();
      } catch {
        if (!hasActiveSliders()) void refreshStatus();
      }
    });
    stream.onerror = () => {
      if (eventStream !== stream) return;
      sseConnected = false;
      syncPolling();
    };
  } catch {
    sseConnected = false;
  }
}
if (typeof document !== 'undefined' && typeof document.addEventListener === 'function') {
  document.addEventListener('visibilitychange', handleVisibilityChange);
}
async function checkAuthStatus() {
  if (!browserUi()) return true;
  try {
    const info = await fetch('/dashboard/auth', { signal: AbortSignal.timeout(3000) }).then((r) =>
      r.ok ? r.json() : null
    );
    const result = info?.result;
    if (result?.authRequired) {
      if (!result.authenticated) {
        showAuthGate(true, '');
        return false;
      }
      const logout = $('auth-logout');
      if (logout) logout.hidden = false;
    }
  } catch {}
  showAuthGate(false, '');
  return true;
}
async function boot() {
  if (!(await checkAuthStatus())) return;
  settings = await api('/dashboard/settings', { timeoutMs: 3000 });
  document.title = settings.title;
  $('title').textContent = settings.title;
  $('setting-title').value = settings.title;
  if ($('setting-font')) $('setting-font').value = settings.font || 'system';
  applyFont(settings.font);
  $('setting-refresh').value = settings.refreshSeconds;
  $('setting-transition').value = settings.defaultTransitionSeconds;
  $('setting-order').value = settings.fixtureOrder.join(',');
  $('setting-labels').value = JSON.stringify(settings.fixtureLabels);
  for (const id of ['fade-seconds', 'cct-seconds']) $(id).value = settings.defaultTransitionSeconds;
  syncRangeCss($('brightness'), $('brightness').value + '%');
  const cached = api('/dashboard/status-cache', { timeoutMs: 3000 })
    .then((value) => {
      status = value;
    })
    .catch((error) => log('Cached state unavailable', { error: error.message }));
  try {
    await refreshMetadata();
    const effects = [...new Set(health.lights.flatMap((x) => x.capabilities.effects))];
    $('effect').innerHTML = effects.map((x) => '<option value="' + esc(x) + '">' + esc(x) + '</option>').join('');
    renderCapabilities();
  } catch (error) {
    log('Metadata refresh failed', { error: error.message });
  }
  await cached;
  renderStatus();
  renderConnection();
  void Promise.allSettled([refreshStatus(), refreshCircadian()]);
  void refreshOverrides();
  if (!isPageHidden()) connectEventStream();
  syncPolling(true);
}
$('brightness').oninput = () => {
  $('brightness-value').textContent = $('brightness').value + '%';
  syncRangeCss($('brightness'), $('brightness').value + '%');
};
document.querySelectorAll('[data-power]').forEach((button) => {
  button.onclick = () =>
    act('Power ' + button.dataset.power, async () => {
      for (const key of targetKeys()) await settleSliderWrites(key);
      return lightAction(button.dataset.power);
    });
});
$('set-brightness').onclick = () =>
  act('Set brightness', () => lightAction('brightness', { value: +$('brightness').value }));
$('fade').onclick = () =>
  act('Fade', () =>
    api('/fade', {
      method: 'POST',
      body: JSON.stringify({
        targets: targets(),
        brightness: +$('brightness').value,
        seconds: +$('fade-seconds').value,
      }),
    })
  );
const NO_COLOR = 'no colour (HSI) support';
const cctPlan =
  (simulate = true) =>
  (light) => {
    const caps = light.capabilities,
      kelvin = +$('kelvin').value,
      brightness = +$('cct-brightness').value,
      args = { brightness, ...(caps.gm_support ? { gm: +$('gm').value } : {}) };
    if (kelvin >= caps.cct_min && kelvin <= caps.cct_max) return { action: 'cct', args: { kelvin, ...args } };
    if (simulate && caps.hsi_support)
      return { action: 'simulated-cct', args: { kelvin, brightness }, note: 'simulated ' + kelvin + 'K' };
    const clamped = Math.max(caps.cct_min, Math.min(caps.cct_max, kelvin));
    return { action: 'cct', args: { kelvin: clamped, ...args }, note: 'clamped to ' + clamped + 'K' };
  };
const sendTransition = (group, queued = 1) =>
  api('/transition', {
    method: 'POST',
    timeoutMs: 15000 + queued * +$('cct-seconds').value * 1000,
    body: JSON.stringify({
      targets: group.all ? 'all' : group.keys,
      action: group.action,
      args: group.args,
      seconds: +$('cct-seconds').value,
    }),
  });
$('set-cct').onclick = () => act('Set CCT', () => runPlanned(cctPlan()));
$('transition-cct').onclick = () => act('Transition CCT', () => runPlanned(cctPlan(false), sendTransition));
const hsiArgs = () => ({
  hue: +$('hue').value,
  saturation: +$('saturation').value,
  brightness: +$('hsi-brightness').value,
});
const hsiPlan = (action, args) => (light) => (light.capabilities.hsi_support ? { action, args } : { skip: NO_COLOR });
$('set-hsi').onclick = () => act('Set HSI', () => runPlanned(hsiPlan('hsi', hsiArgs())));
$('transition-hsi').onclick = () => act('Transition HSI', () => runPlanned(hsiPlan('hsi', hsiArgs()), sendTransition));
$('set-color').onclick = () =>
  act('Set color', () =>
    runPlanned(hsiPlan('color', { color: $('color').value, brightness: +$('hsi-brightness').value }))
  );
const EFFECT_SPEED = ['lightning', 'faulty-bulb', 'pulsing'],
  EFFECT_PALETTE = ['tv', 'fire', 'fireworks', 'cop-car'],
  EFFECT_TINT = ['paparazzi', 'lightning', 'faulty-bulb', 'pulsing', 'strobe', 'explosion'],
  EFFECT_COLOR = ['faulty-bulb', 'pulsing'];
const wantsEffectColor = (name) => EFFECT_COLOR.includes(name) && $('effect-tint').value === 'color';
const effectArgs = (light) => {
  const name = $('effect').value,
    caps = light?.capabilities || {},
    args = { name, brightness: +$('effect-brightness').value, frequency: +$('effect-frequency').value };
  if (EFFECT_SPEED.includes(name)) args.speed = +$('effect-speed').value;
  if (EFFECT_PALETTE.includes(name)) args.palette = +$('effect-palette').value;
  else if (name === 'party-lights') args.saturation = +$('effect-saturation').value;
  else if (wantsEffectColor(name) && caps.hsi_support) {
    args.hue = +$('effect-hue').value;
    args.saturation = +$('effect-saturation').value;
  } else if (EFFECT_TINT.includes(name)) {
    const kelvin = +$('effect-kelvin').value;
    args.kelvin = caps.cct_min ? Math.max(caps.cct_min, Math.min(caps.cct_max, kelvin)) : kelvin;
    if (caps.gm_support) args.gm = +$('effect-gm').value;
  }
  return args;
};
$('set-effect').onclick = () =>
  act('Apply effect', () =>
    runPlanned((light) => {
      const args = effectArgs(light);
      if (!light.capabilities.effects?.includes(args.name)) return { skip: 'no ' + args.name + ' effect' };
      const notes = [
        wantsEffectColor(args.name) && !light.capabilities.hsi_support ? 'white tint (no colour)' : '',
        args.kelvin !== undefined && args.kelvin !== +$('effect-kelvin').value ? 'clamped to ' + args.kelvin + 'K' : '',
      ].filter(Boolean);
      return { action: 'effect', args, note: notes.join(', ') || undefined };
    })
  );
$('effect-animation').onclick = () =>
  act('Effect animation speed', () => lightAction('effect-animation-speed', { value: +$('effect-speed').value }));
$('trigger-effect').onclick = () => act('Trigger effect', () => lightAction('effect-trigger'));
$('stop-effect').onclick = () => act('Stop effect', () => lightAction('effect-stop'));
$('set-fan').onclick = () =>
  act('Set fan', () => {
    const mode = $('fan-mode').value,
      args = mode === 'manual' ? { rpm: +$('fan-rpm').value } : {};
    return runPlanned(
      (light) =>
        status?.fans?.[light.key]?.supported?.[mode] === false
          ? { skip: 'no ' + mode + ' fan mode' }
          : light.capabilities.fan_support === false
            ? { skip: 'no fan' }
            : { action: 'fan', args },
      (group) =>
        api('/fans', {
          method: 'POST',
          body: JSON.stringify({ targets: group.all ? 'all' : group.keys, mode, ...args }),
        })
    );
  });
$('fan-info').onclick = () => act('Fan state', () => api('/fans'));
const override = async (minutes) => {
  const result = await api('/overrides', {
    method: 'POST',
    body: JSON.stringify({ targets: targets(), ...(minutes === undefined ? {} : { minutes }) }),
  });
  applyOverrideMap(result);
  return result;
};
$('hold-never').onchange = () => {
  $('hold-minutes').disabled = $('hold-never').checked;
};
$('hold').onclick = () =>
  act('Hold automation', () => override($('hold-never').checked ? 'never' : +$('hold-minutes').value));
$('resume').onclick = () =>
  act('Resume automation', async () => {
    const result = await override(0);
    await applyCircadianBatch(targetKeys());
    return result;
  });
$('override-status').onclick = () => act('Override status', () => override());
const advancedArgs = () => JSON.parse($('advanced-args').value);
$('advanced-run').onclick = () => act('Advanced action', () => lightAction($('advanced-action').value, advancedArgs()));
$('advanced-batch').onclick = () =>
  act('Advanced batch', () =>
    api('/batch', {
      method: 'POST',
      body: JSON.stringify({ targets: targets(), action: $('advanced-action').value, args: advancedArgs() }),
    })
  );
$('advanced-broadcast').onclick = () =>
  act('Mesh broadcast', () =>
    api('/batch', {
      method: 'POST',
      body: JSON.stringify({
        targets: targets(),
        action: $('advanced-action').value,
        args: advancedArgs(),
        broadcast: true,
      }),
    })
  );
$('automatic-cct').onclick = () =>
  act('Automatic CCT', () => {
    const keys = targetKeys();
    if (!keys.length) return [];
    const kelvin = +$('kelvin').value,
      brightness = +$('automatic-brightness').value;
    if (health?.features?.automaticCctBatch) {
      const anyGm = keys.some((key) => lightByKey(key)?.capabilities?.gm_support);
      return api('/auto-cct', {
        method: 'POST',
        body: JSON.stringify({
          targets: selected() === 'all' ? 'all' : keys,
          kelvin,
          brightness,
          ...(anyGm ? { gm: +$('gm').value } : {}),
        }),
      });
    }
    return mapBounded(keys, FLEET_ACTION_CONCURRENCY, (key) => {
      const light = lightByKey(key);
      return api('/lights/' + encodeURIComponent(key) + '/auto-cct', {
        method: 'POST',
        body: JSON.stringify({
          kelvin,
          brightness,
          ...(light?.capabilities?.gm_support ? { gm: +$('gm').value } : {}),
        }),
      });
    });
  });
$('product-info').onclick = () =>
  act('Product information', () =>
    mapBounded(targetKeys(), FLEET_ACTION_CONCURRENCY, (key) => api('/lights/' + encodeURIComponent(key) + '/info'))
  );
const withMetadata = async (operation) => {
  const result = await operation();
  await refreshMetadata();
  return result;
};
const gid = () => encodeURIComponent($('group-id').value);
$('group-list').onclick = () => act('Groups', () => api($('group-id').value ? '/groups/' + gid() : '/groups'));
$('group-create').onclick = () =>
  act('Create group', () =>
    withMetadata(() => api('/groups', { method: 'POST', body: JSON.stringify({ name: $('group-name').value }) }))
  );
$('group-rename').onclick = () =>
  act('Rename group', () =>
    withMetadata(() =>
      api('/groups/' + gid() + '/rename', { method: 'POST', body: JSON.stringify({ name: $('group-name').value }) })
    )
  );
const member = (remove) =>
  api('/groups/' + gid() + '/members', {
    method: 'POST',
    body: JSON.stringify({ member: $('group-member').value, remove }),
  });
$('group-add').onclick = () => act('Add group member', () => withMetadata(() => member(false)));
$('group-remove').onclick = () => act('Remove group member', () => withMetadata(() => member(true)));
const native = (action) =>
  api('/groups/' + gid() + '/native', {
    method: 'POST',
    body: JSON.stringify({
      action,
      ...($('group-address').value ? { address: Number($('group-address').value) } : {}),
    }),
  });
$('group-native-enable').onclick = () => act('Enable native group', () => native('enable'));
$('group-native-sync').onclick = () => act('Sync native group', () => native('sync'));
$('group-native-disable').onclick = () => act('Disable native group', () => native('disable'));
$('group-delete').onclick = () =>
  act('Delete group', () => withMetadata(() => api('/groups/' + gid(), { method: 'DELETE' })));
const collection = () => $('collection').value,
  key = () => encodeURIComponent($('saved-key').value),
  base = () => '/library/' + collection();
$('saved-list').onclick = () => act('List ' + collection(), () => api(base()));
$('saved-show').onclick = () => act('Show saved state', () => api(base() + '/' + key()));
$('saved-save').onclick = () =>
  act('Save state', () =>
    api(base(), { method: 'POST', body: JSON.stringify({ name: $('saved-key').value, keys: targets() }) })
  );
$('saved-update').onclick = () =>
  act('Update state', () =>
    api(base() + '/' + key(), { method: 'POST', body: JSON.stringify({ name: $('saved-key').value, keys: targets() }) })
  );
$('saved-recall').onclick = () =>
  act('Recall state', async () => {
    const seconds = $('saved-seconds').value ? { seconds: +$('saved-seconds').value } : {},
      recall = (extra) =>
        api(base() + '/' + key() + '/recall', { method: 'POST', body: JSON.stringify({ ...extra, ...seconds }) });
    if (collection() !== 'presets' || selected() === 'all') return recall({});
    const keys = targetKeys();
    if (!keys.length) throw new Error('Select at least one light');
    const results = {};
    for (const target of keys) results[target] = await recall({ target });
    return results;
  });
$('saved-delete').onclick = () => act('Delete state', () => api(base() + '/' + key(), { method: 'DELETE' }));
const startProgram = (body) =>
  api('/programs', { method: 'POST', body: JSON.stringify({ ...body, targets: targets() }) });
$('program-start').onclick = () => act('Start timeline', () => startProgram(JSON.parse($('program-json').value)));
$('jobs-list').onclick = () => act('Jobs', () => api('/programs'));
$('job-stop').onclick = () =>
  act('Stop job', () => api('/programs/' + encodeURIComponent($('job-id').value), { method: 'DELETE' }));
$('audio-start').onclick = () =>
  act('Start audio file', () =>
    startProgram({
      kind: 'audio',
      duration: +$('media-seconds').value,
      maxBrightness: +$('media-max').value,
      gain: 3,
      restore: true,
      source: { kind: 'audio-file', file: $('audio-path').value },
    })
  );
$('image-start').onclick = () =>
  act('Start image file', () =>
    startProgram({
      kind: 'picker',
      duration: +$('media-seconds').value,
      maxBrightness: +$('media-max').value,
      restore: true,
      source: { kind: 'image-file', file: $('image-path').value },
    })
  );
async function stopCapture() {
  if (!capture) return;
  clearInterval(capture.timer);
  capture.stream.getTracks().forEach((x) => {
    x.stop();
  });
  if (capture.audio) await capture.audio.close();
  await api('/programs/' + capture.job, { method: 'DELETE' }).catch(() => {});
  $('camera-preview').classList.remove('active');
  capture = undefined;
  log('Live capture stopped');
}
async function startCamera() {
  await stopCapture();
  const stream = await navigator.mediaDevices.getUserMedia({ video: true });
  const job = await startProgram({
    kind: 'picker',
    duration: +$('media-seconds').value,
    maxBrightness: +$('media-max').value,
    restore: true,
    source: { kind: 'samples', media: 'image' },
  });
  const video = $('camera-preview'),
    canvas = $('camera-canvas');
  video.srcObject = stream;
  await video.play();
  video.classList.add('active');
  const ctx = canvas.getContext('2d', { willReadFrequently: true });
  const timer = setInterval(async () => {
    canvas.width = 64;
    canvas.height = 36;
    ctx.drawImage(video, 0, 0, 64, 36);
    const data = ctx.getImageData(0, 0, 64, 36).data;
    let r = 0,
      g = 0,
      b = 0,
      n = 0;
    for (let i = 0; i < data.length; i += 16) {
      r += data[i];
      g += data[i + 1];
      b += data[i + 2];
      n++;
    }
    await api('/programs/' + job.id + '/sample', {
      method: 'POST',
      body: JSON.stringify({ rgb: [r / n, g / n, b / n] }),
    }).catch((error) => log('Camera sample failed', { error: error.message }));
  }, 500);
  capture = { stream, job: job.id, timer };
}
async function startMicrophone() {
  await stopCapture();
  const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
  const audio = new AudioContext(),
    source = audio.createMediaStreamSource(stream),
    analyser = audio.createAnalyser();
  analyser.fftSize = 1024;
  source.connect(analyser);
  const samples = new Float32Array(analyser.fftSize);
  const job = await startProgram({
    kind: 'audio',
    duration: +$('media-seconds').value,
    maxBrightness: +$('media-max').value,
    gain: 3,
    restore: true,
    source: { kind: 'samples', media: 'audio' },
  });
  const timer = setInterval(async () => {
    analyser.getFloatTimeDomainData(samples);
    let total = 0;
    for (const value of samples) total += value * value;
    await api('/programs/' + job.id + '/sample', {
      method: 'POST',
      body: JSON.stringify({ rms: Math.sqrt(total / samples.length) }),
    }).catch((error) => log('Microphone sample failed', { error: error.message }));
  }, 250);
  capture = { stream, job: job.id, timer, audio };
}
$('camera-start').onclick = () => act('Start browser camera', startCamera);
$('microphone-start').onclick = () => act('Start browser microphone', startMicrophone);
$('capture-stop').onclick = () => act('Stop live capture', stopCapture);
$('mesh-inspect').onclick = () => act('Inspect mesh', () => api('/mesh/inspect'));
$('mesh-discover').onclick = () => act('Discover mesh devices', () => api('/mesh/discover'));
const database = () => $('database-path').value;
$('desktop-preview').onclick = () =>
  act('Preview Desktop import', () =>
    api('/desktop/import', { method: 'POST', body: JSON.stringify({ database: database() }) })
  );
$('desktop-apply').onclick = () =>
  act('Apply Desktop import', () =>
    api('/desktop/import', { method: 'POST', body: JSON.stringify({ database: database(), apply: true }) })
  );
$('mesh-import-keys').onclick = () =>
  act('Import Device Keys', () =>
    api('/mesh/keys', { method: 'POST', body: JSON.stringify({ database: database() }) })
  );
if ($('setting-font')) {
  $('setting-font').onchange = () => applyFont($('setting-font').value);
}
$('save-settings').onclick = () =>
  act('Save dashboard settings', async () => {
    settings = await api('/dashboard/settings', {
      method: 'POST',
      body: JSON.stringify({
        title: $('setting-title').value,
        font: $('setting-font')?.value || 'system',
        refreshSeconds: +$('setting-refresh').value,
        defaultTransitionSeconds: +$('setting-transition').value,
        fixtureOrder: $('setting-order')
          .value.split(',')
          .map((value) => value.trim())
          .filter(Boolean),
        fixtureLabels: JSON.parse($('setting-labels').value),
      }),
    });
    $('title').textContent = settings.title;
    applyFont(settings.font);
    rebuildTargets();
    syncPolling();
    return settings;
  });
$('refresh').onclick = refreshStatus;
$('clear-log').onclick = () => {
  $('log').textContent = '';
};
const authForm = $('auth-form');
if (authForm)
  authForm.onsubmit = async (event) => {
    event.preventDefault();
    const key = $('auth-key')?.value || '';
    try {
      await api('/dashboard/auth', { method: 'POST', body: JSON.stringify({ apiKey: key }) });
      if ($('auth-key')) $('auth-key').value = '';
      showAuthGate(false, '');
      const logout = $('auth-logout');
      if (logout) logout.hidden = false;
      await boot();
    } catch (error) {
      showAuthGate(true, error.message);
    }
  };
const authLogout = $('auth-logout');
if (authLogout)
  authLogout.onclick = async () => {
    await fetch('/dashboard/auth', { method: 'DELETE' }).catch(() => {});
    showAuthGate(true, 'Signed out');
  };
boot().catch((error) => log('Dashboard failed to start', { error: error.message }));
function browserUi() {
  return typeof window !== 'undefined' && typeof location !== 'undefined' && !!document.body;
}
function kelvinRgb(kelvin) {
  const t = Math.max(1000, Math.min(40000, kelvin)) / 100,
    clamp = (value) => Math.round(Math.max(0, Math.min(255, value)));
  const r = t <= 66 ? 255 : 329.698727446 * (t - 60) ** -0.1332047592,
    g = t <= 66 ? 99.4708025861 * Math.log(t) - 161.1195681661 : 288.1221695283 * (t - 60) ** -0.0755148492,
    b = t >= 66 ? 255 : t <= 19 ? 0 : 138.5177312231 * Math.log(t - 10) - 305.0447927307;
  return 'rgb(' + clamp(r) + ' ' + clamp(g) + ' ' + clamp(b) + ')';
}
function lightColor(state, kelvin) {
  if (!state || state.sleep) return null;
  if (state.mode === 'hsi')
    return (
      'hsl(' + (state.hue ?? 0) + ' ' + (state.sat ?? 100) + '% ' + Math.round(100 - (state.sat ?? 100) / 2) + '%)'
    );
  if (state.mode === 'cct') return kelvinRgb(state.cct ?? kelvin);
  return null;
}
function paintSwatch(card, state, kelvin, brightness) {
  const color = lightColor(state, kelvin),
    swatch = card.querySelector?.('[data-card-swatch]');
  card.setAttribute?.(
    'data-effect',
    state && !state.sleep && state.mode !== 'cct' && state.mode !== 'hsi' ? 'true' : 'false'
  );
  for (const node of [card, swatch]) {
    node?.style?.setProperty?.('--light', color ?? '#2b332f');
    node?.style?.setProperty?.('--glow', color ? String(Math.max(0.35, Math.min(1, brightness / 60))) : '0');
  }
}
function toast(message, kind = 'ok', detail) {
  if (!browserUi()) return;
  const root = $('toasts');
  if (!root) return;
  const item = document.createElement('div');
  item.className = 'toast ' + kind;
  item.setAttribute('role', kind === 'error' ? 'alert' : 'status');
  const title = document.createElement('strong');
  title.textContent = message;
  item.append(title);
  if (detail) {
    const body = document.createElement('span');
    body.textContent = detail;
    item.append(body);
  }
  root.append(item);
  while (root.children.length > 4) root.firstElementChild.remove();
  setTimeout(
    () => {
      item.classList.add('leaving');
      setTimeout(() => item.remove(), 250);
    },
    kind === 'error' ? 7000 : 2600
  );
}
function notify(label, value) {
  const latest = $('activity-latest');
  if (!latest) return;
  const failed = String(label).startsWith('ERROR');
  latest.textContent =
    new Date().toLocaleTimeString() + ' · ' + label + (failed && value?.error ? ' — ' + value.error : '');
  latest.setAttribute?.('data-error', failed ? 'true' : 'false');
  if (failed) toast(String(label).replace(/^ERROR: /, ''), 'error', value?.error);
}
function initUi() {
  if (!browserUi()) return;
  const tabs = [...document.querySelectorAll('[data-tab]')],
    panels = [...document.querySelectorAll('[data-panel]')];
  const names = tabs.map((tab) => tab.dataset.tab);
  for (const tab of tabs) {
    tab.id = 'tab-' + tab.dataset.tab;
    const own = panels.filter((panel) => panel.dataset.panel === tab.dataset.tab);
    own.forEach((panel, index) => {
      panel.id ||= 'panel-' + tab.dataset.tab + '-' + index;
      panel.setAttribute('role', 'tabpanel');
      panel.setAttribute('aria-labelledby', tab.id);
    });
    tab.setAttribute('aria-controls', own.map((panel) => panel.id).join(' '));
  }
  const show = (name, focus) => {
    if (!names.includes(name)) name = 'lights';
    for (const tab of tabs) {
      const active = tab.dataset.tab === name;
      tab.setAttribute('aria-selected', String(active));
      tab.tabIndex = active ? 0 : -1;
      if (active && focus) tab.focus();
    }
    document.documentElement.dataset.view = name;
    for (const panel of panels) panel.hidden = panel.dataset.panel !== 'always' && panel.dataset.panel !== name;
    try {
      localStorage.setItem('amaran-tab', name);
    } catch {}
    if (location.hash !== '#' + name) history.replaceState(null, '', '#' + name);
    if (name === 'circadian' && !authRequired) {
      if (settings && !circadianRefreshing) {
        circadianDirty = false;
        void refreshCircadian();
      }
      if (!circadianTable && !circadianTableLoading) {
        void refreshCircadianTable();
      }
    }
  };
  for (const tab of tabs) {
    tab.onclick = () => show(tab.dataset.tab);
    tab.onkeydown = (event) => {
      const step = event.key === 'ArrowRight' ? 1 : event.key === 'ArrowLeft' ? -1 : 0;
      if (!step) return;
      event.preventDefault();
      show(names[(names.indexOf(tab.dataset.tab) + step + names.length) % names.length], true);
    };
  }
  let initial = location.hash.slice(1);
  if (!names.includes(initial)) {
    try {
      initial = localStorage.getItem('amaran-tab') || 'lights';
    } catch {
      initial = 'lights';
    }
  }
  show(initial);
  window.addEventListener('hashchange', () => show(location.hash.slice(1)));
  const pair = (range, number, after) => {
    range.oninput = () => {
      number.value = range.value;
      syncRangeCss(range);
      after?.();
    };
    number.addEventListener('input', () => {
      range.value = number.value;
      syncRangeCss(range);
      after?.();
    });
    syncRangeCss(range);
  };
  const markKelvin = () => {
    for (const chip of document.querySelectorAll('[data-kelvin]'))
      chip.setAttribute('aria-pressed', String(chip.dataset.kelvin === $('kelvin').value));
  };
  pair($('kelvin-range'), $('kelvin'), markKelvin);
  markKelvin();
  for (const chip of document.querySelectorAll('[data-kelvin]'))
    chip.onclick = () => {
      $('kelvin').value = chip.dataset.kelvin;
      $('kelvin-range').value = chip.dataset.kelvin;
      syncRangeCss($('kelvin-range'));
      markKelvin();
      $('set-cct').click();
    };
  const preview = () => {
    const sat = +$('saturation').value;
    $('hsi-preview').style.setProperty(
      '--light',
      'hsl(' + +$('hue').value + ' ' + sat + '% ' + Math.round(100 - sat / 2) + '%)'
    );
  };
  pair($('hue-range'), $('hue'), preview);
  $('saturation').addEventListener('input', preview);
  preview();
  $('color-picker').oninput = () => {
    $('color').value = $('color-picker').value;
  };
  $('color').addEventListener('input', () => {
    if (/^#[0-9a-f]{6}$/i.test($('color').value.trim())) $('color-picker').value = $('color').value.trim();
  });
  for (const id of ['effect', 'effect-tint', 'fan-mode']) $(id).addEventListener('change', renderCapabilities);
  renderCapabilities();
  $('clear-log').addEventListener('click', (event) => {
    event.preventDefault();
    event.stopPropagation();
    $('activity-latest').textContent = 'Cleared.';
    $('activity-latest').setAttribute('data-error', 'false');
  });
  if ($('table-date') && !$('table-date').value) $('table-date').value = localIsoDate();
  for (const id of ['table-date', 'table-interval', 'table-curves', 'table-weather']) {
    $(id)?.addEventListener('change', () => void refreshCircadianTable());
  }
  $('table-load')?.addEventListener('click', () => void refreshCircadianTable());
  $('table-csv')?.addEventListener('click', exportCircadianTableCsv);
  for (const btn of document.querySelectorAll('[data-table-date]')) {
    btn.onclick = () => {
      const year = new Date().getFullYear();
      const preset = btn.dataset.tableDate;
      const next = preset === 'summer' ? year + '-06-21' : preset === 'winter' ? year + '-12-21' : localIsoDate();
      if ($('table-date')) $('table-date').value = next;
      void refreshCircadianTable();
    };
  }
}
initUi();
