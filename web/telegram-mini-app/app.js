const telegram = window.Telegram?.WebApp;
const form = document.querySelector("#search");
const results = document.querySelector("#results");
const status = document.querySelector("#status");
const submit = document.querySelector("#search-button");
const confirm = document.querySelector("#confirm");
const devicePicker = document.querySelector("#device");
const deviceStatus = document.querySelector("#device-status");
const searchPanel = document.querySelector("#search-panel");
const downloadsPanel = document.querySelector("#downloads-panel");
const historyList = document.querySelector("#download-history");
const historyStatus = document.querySelector("#history-status");
const historyRefresh = document.querySelector("#history-refresh");
let shared = null;
let searching = false;
let historyRevision = 0;
const labels = {
 cached: "متوفر في كاش TorBox", not_cached: "غير مخزّن في TorBox",
 unknown: "الكاش غير متحقق", not_checkable: "الكاش غير قابل للتحقق",
 submitted: "أُرسل للمحمّل", completed: "اكتمل التنزيل", failed: "تعذّر بدء التنزيل",
 downloading: "جارٍ التنزيل على جهازك", download_failed: "تعذّر إكمال التنزيل",
 waiting_provider: "بانتظار TorBox", needs_selection: "النسخة تحتاج اختيار ملفات",
 provider_wait_expired: "انتهت مهلة انتظار TorBox",
 provider_ready: "الملفات جاهزة في TorBox", cache_miss: "النسخة الآن خارج الكاش",
 submission_unknown: "تعذّر تأكيد الإرسال. تحقّق من جهازك قبل إعادة الطلب.",
 cancelled: "أُلغي الطلب",
};
const terminal = new Set(["completed", "failed", "download_failed", "cache_miss", "cancelled", "needs_selection", "provider_wait_expired"]);
telegram?.ready();
telegram?.expand();

async function request(path, data) {
 if (!telegram?.initData) throw new Error("افتح التطبيق من زر البوت داخل تيليجرام.");
 const response = await fetch(path, {
  method: data ? "POST" : "GET",
  headers: {"Content-Type":"application/json", "X-Telegram-Init-Data":telegram.initData},
  body: data ? JSON.stringify(data) : undefined,
 });
 if (response.status === 401) throw new Error("أعد فتح التطبيق من حساب تيليجرام المرتبط بالبوت.");
 if (response.status === 409) throw new Error("أكّد السماح بتجهيز النسخة على TorBox أولًا.");
 if (response.status === 429) throw new Error("فيه طلب قيد التنفيذ. جرّب بعد ما ينتهي.");
 if (response.status === 404) throw new Error("انتهت صلاحية الإصدار المختار. ابحث عنه مرة ثانية.");
 if (response.status === 503) throw new Error("جهاز التنزيل غير متصل. افتح TorrentX على الجهاز.");
 if (response.status === 504) throw new Error("انتهت مهلة الطلب على الجهاز.");
 if (!response.ok) throw new Error("تعذّر الاتصال بـTorrentX. تحقّق أن جهاز الـPC شغّال.");
 return response.json();
}

async function api(path, data) {
 let result = await request(path, data);
 while (result.pending) {
  await new Promise(resolve => setTimeout(resolve, 1400));
  result = await request("/api/jobs/" + result.pending);
 }
 if (result.error) {
  const errors = {
   choice_expired:"انتهت صلاحية الاختيار. ابحث مرة ثانية على نفس الجهاز.",
   provider_confirmation_required:"أكّد تجهيز النسخة في TorBox أولًا.",
   torrentx_unavailable:"تعذّر الوصول إلى TorrentX على الجهاز.",
   device_busy:"الجهاز ينفّذ طلبًا آخر. جرّب بعد ما ينتهي.",
  };
  throw new Error(errors[result.error] || "تعذّر تنفيذ الطلب على الجهاز.");
 }
 return result;
}

function updateSearchButton() {
 submit.disabled = searching || shared === null || (shared && !devicePicker.selectedOptions[0]?.dataset.online);
}

devicePicker.addEventListener("change", () => {
 results.replaceChildren();
 status.textContent = "";
 updateSearchButton();
 if (!downloadsPanel.hidden) loadHistory();
});

async function refreshDevices() {
 if (!telegram?.initData) return;
 try {
  const response = await fetch("/api/devices", {"headers":{"X-Telegram-Init-Data":telegram.initData}});
  if (response.status === 404) {
   const initial = shared === null;
   if (shared === null) status.textContent = "";
   shared = false; // Personal installation.
   updateSearchButton();
   if (initial && !downloadsPanel.hidden) loadHistory();
   return;
  }
  if (!response.ok) {
   if (shared === null) status.textContent = response.status === 401
    ? "أعد فتح التطبيق من داخل تيليجرام."
    : "تعذّر تحديد جهاز التنزيل. جارٍ إعادة المحاولة.";
   if (shared === null && !downloadsPanel.hidden) historyStatus.textContent = status.textContent;
   return;
  }
  const {devices} = await response.json();
  if (!Array.isArray(devices)) return;
  const initial = shared === null;
  if (initial) status.textContent = "";
  shared = true;
  document.querySelector("#devices").hidden = false;
  const previous = devicePicker.value;
  const wasOnline = Boolean(devicePicker.selectedOptions[0]?.dataset.online);
  devicePicker.replaceChildren();
  for (const device of devices) {
   const option = element("option", device.name + (device.online ? "" : " · غير متصل"));
   option.value = device.id;
   if (device.online) option.dataset.online = "yes";
   devicePicker.append(option);
  }
  if (devices.some(device => device.id === previous)) devicePicker.value = previous;
  else {
   const online = devices.find(device => device.online);
   if (online) devicePicker.value = online.id;
  }
  if (previous && previous !== devicePicker.value) {
   results.replaceChildren();
   status.textContent = "";
  }
  deviceStatus.textContent = devices.length ? "" : "اربط جهازك حتى تبدأ البحث.";
  updateSearchButton();
  if (!downloadsPanel.hidden && (initial || previous !== devicePicker.value
      || wasOnline !== Boolean(devicePicker.selectedOptions[0]?.dataset.online))) loadHistory();
 } catch {
  if (shared) deviceStatus.textContent = "تعذّر تحديث الأجهزة.";
  else if (shared === null) status.textContent = "تعذّر تحديد جهاز التنزيل. جارٍ إعادة المحاولة.";
  if (shared === null && !downloadsPanel.hidden) historyStatus.textContent = status.textContent;
 }
}

document.querySelector("#pair-device").addEventListener("click", () => {
 const details = document.querySelector("#pair-details");
 details.hidden = !details.hidden;
 document.querySelector("#pair-device").setAttribute("aria-expanded", String(!details.hidden));
});

updateSearchButton();
if (!telegram?.initData) status.textContent = "افتح التطبيق من زر البوت داخل تيليجرام.";
document.querySelector("#show-search").addEventListener("click", () => showDownloads(false));
document.querySelector("#show-downloads").addEventListener("click", () => showDownloads(true));
historyRefresh.addEventListener("click", loadHistory);
if (new URLSearchParams(window.location.search).get("view") === "downloads") showDownloads(true);
refreshDevices();
setInterval(refreshDevices, 5000);

function element(tag, text = "", className) {
 const node = document.createElement(tag);
 node.textContent = text;
 if (className) node.className = className;
 return node;
}

function showDownloads(show) {
 document.querySelector("#catalog-panel").hidden = true;
 document.querySelector("#show-catalog").setAttribute("aria-pressed", "false");
 searchPanel.hidden = show;
 downloadsPanel.hidden = !show;
 document.querySelector("#show-search").setAttribute("aria-pressed", String(!show));
 document.querySelector("#show-downloads").setAttribute("aria-pressed", String(show));
 document.querySelector("#screen-title").textContent = show ? "تنزيلاتي" : "ابحث عن إصدار";
 if (show) loadHistory();
}

function historyPath(path, device) {
 return device ? path + "?device=" + encodeURIComponent(device) : path;
}

async function loadHistory() {
 const revision = ++historyRevision;
 historyList.replaceChildren();
 historyRefresh.disabled = true;
 if (!telegram?.initData || shared === null) {
  historyStatus.textContent = telegram?.initData ? "جارٍ تحديد جهاز التنزيل…" : "افتح التطبيق من داخل تيليجرام.";
  return;
 }
 const device = shared ? devicePicker.value : null;
 if (shared && (!device || !devicePicker.selectedOptions[0]?.dataset.online)) {
  historyStatus.textContent = device ? "وصّل جهاز التنزيل لعرض سجله." : "اربط جهازًا لعرض تنزيلاته.";
  return;
 }
 historyStatus.textContent = "جارٍ قراءة سجل التنزيلات…";
 try {
  const report = await api(historyPath("/api/downloads", device));
  if (revision !== historyRevision) return;
  historyList.replaceChildren(...report.downloads.map(item => historyItem(item, device)));
  historyStatus.textContent = report.downloads.length ? "" : "لم تبدأ أي تنزيل من هذا التطبيق بعد.";
 } catch (error) {
  if (revision === historyRevision) historyStatus.textContent = error.message;
 } finally {
  if (revision === historyRevision) historyRefresh.disabled = false;
 }
}

function historyItem(item, device) {
 const row = element("li");
 const title = element("h2", item.title || "إصدار سابق", "release-title");
 title.dir = "auto";
 const details = element("div", "", "history-details");
 const state = element("span", "", "history-state");
 state.setAttribute("role", "status");
 const button = element("button", "تحقّق من الحالة", "release-action");
 button.type = "button";
 const setStatus = current => {
  row.dataset.state = current.state;
  state.textContent = receiptText(current);
  button.hidden = terminal.has(current.state);
 };
 setStatus(item);
 details.append(state, button);
 if (Number.isInteger(item.submitted_at)) {
  const date = new Date(item.submitted_at * 1000);
  const time = element("time", date.toLocaleString("ar", {dateStyle:"medium", timeStyle:"short"}), "specs history-time");
  time.dateTime = date.toISOString();
  details.append(time);
 }
 button.addEventListener("click", async () => {
  button.disabled = true;
  try {
   setStatus(await api(historyPath("/api/download/" + item.id, device)));
  } catch (error) {
   state.textContent = error.message;
  } finally {
   button.disabled = false;
  }
 });
 row.append(title, details);
 return row;
}

function receiptText(current) {
 const text = labels[current.state] || labels.submission_unknown;
 return current.files_total > 1 && Number.isInteger(current.files_completed)
  ? text + ` · ${current.files_completed}/${current.files_total} ملفات` : text;
}

const displayValue = value => Array.isArray(value) ? value.filter(x => ["number","string"].includes(typeof x)).join(" / ")
 : ["number","string"].includes(typeof value) ? String(value) : "";

function release(item) {
 const card = element("li", "");
 card.dataset.cache = item.cache;
 const title = element("h2", item.title, "release-title");
 title.dir = "auto";
 card.append(title);
 const values = Object.fromEntries(Object.entries(item.specs).map(([key,value]) => [key, displayValue(value)]));
 const resolution = values.resolution ? values.resolution + "p" : "";
 const specs = [resolution, values.release_source, values.source_format, values.video_codec].filter(Boolean);
 if (specs.length) {
  const facts = element("p", specs.join(" · "), "specs");
  facts.dir = "ltr";
  card.append(facts);
 }
 const meta = element("div", "", "meta");
 meta.append(element("span", labels[item.cache] || labels.unknown, "cache"));
 if (Number.isFinite(item.size_bytes)) {
  const size = element("bdi", (item.size_bytes / 1e9).toFixed(2) + " GB", "size");
  size.dir = "ltr";
  meta.append(size);
 }
 if (Number.isInteger(item.seeders) && (item.cache !== "cached" || item.seeders >= 10)) {
  meta.append(element("span", "سيدرز " + item.seeders, "specs"));
 }
 card.append(meta);
 const button = element("button", "اختر للتنزيل", "release-action");
 const receipt = element("span", "", "receipt");
 const refresh = element("button", "تحقّق من الحالة", "release-action");
 refresh.type = "button";
 refresh.hidden = true;
 refresh.addEventListener("click", () => {
  refresh.hidden = true;
  checkDownload(item, button, receipt, refresh, 0, 0);
 });
 receipt.setAttribute("aria-live", "polite");
 button.addEventListener("click", () => {
  confirm.returnValue = "";
  document.querySelector("#chosen").textContent = item.title;
  confirm.showModal();
  confirm.onclose = () => {
   if (confirm.returnValue === "download") download(item, button, receipt, refresh);
  };
 });
 card.append(button, " ", receipt, " ", refresh);
 return card;
}

async function download(item, button, receipt, refresh) {
 button.disabled = true;
 receipt.textContent = "جارٍ إرسال الطلب…";
 try {
  const response = await api("/api/download", {id:item.id, device:item.device, allow_provider_download:item.cache !== "cached"});
  renderReceipt(response, item, button, receipt, refresh, 0);
 } catch (error) {
  receipt.textContent = error.message;
  button.disabled = false;
 }
}

async function checkDownload(item, button, receipt, refresh, attempt, failures) {
 if (!receipt.isConnected) return;
 try {
  const path = "/api/download/" + item.id + (item.device ? "?device=" + encodeURIComponent(item.device) : "");
  renderReceipt(await api(path), item, button, receipt, refresh, attempt);
 } catch (error) {
  if (failures < 2) {
   setTimeout(() => checkDownload(item, button, receipt, refresh, attempt, failures + 1), 5000);
  } else {
   receipt.textContent = error.message;
   refresh.hidden = false;
  }
 }
}

function renderReceipt(response, item, button, receipt, refresh, attempt) {
 receipt.textContent = receiptText(response);
 if (response.state === "cache_miss") {
  item.cache = "not_cached";
  button.closest("li").dataset.cache = "not_cached";
  button.closest("li").querySelector(".cache").textContent = labels.not_cached;
  button.disabled = false;
 }
 if (terminal.has(response.state)) return;
 if (response.job_id && response.state !== "submission_unknown" && attempt < 30) {
  setTimeout(() => checkDownload(item, button, receipt, refresh, attempt + 1, 0), 5000);
 } else {
  refresh.hidden = false;
 }
}

form.addEventListener("submit", async event => {
 event.preventDefault();
 if (submit.disabled) return;
 results.replaceChildren();
 searching = true;
 updateSearchButton();
 status.textContent = "جارٍ البحث وفحص الكاش…";
 const device = shared ? devicePicker.value : undefined;
 const data = {...Object.fromEntries(new FormData(form)), device};
 try {
  const report = await api("/api/search", data);
  if (shared && device !== devicePicker.value) return;
  results.replaceChildren(...report.releases.map(item => release({...item, device})));
  status.textContent = report.releases.length
   ? String(report.releases.length) + " إصدار" + (report.partial ? " · بعض المصادر لم تستجب" : "")
   : report.failed ? "مصادر البحث لم تستجب. جرّب مرة ثانية." : "ما حصلنا إصدارات للاسم هذا.";
 } catch (error) {
  if (!shared || device === devicePicker.value) status.textContent = error.message;
 } finally {
  searching = false;
  updateSearchButton();
 }
});
