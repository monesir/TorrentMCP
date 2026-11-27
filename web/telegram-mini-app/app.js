const telegram = window.Telegram?.WebApp;
const form = document.querySelector("#search");
const results = document.querySelector("#results");
const status = document.querySelector("#status");
const submit = document.querySelector("#search-button");
const confirm = document.querySelector("#confirm");
const pending = new Map();
const devicePicker = document.querySelector("#device");
const deviceStatus = document.querySelector("#device-status");
let shared = false;
let searching = false;
let pairingTimer;
const labels = {
 cached: "متوفر في كاش TorBox", not_cached: "غير مخزّن في TorBox",
 unknown: "الكاش غير متحقق", not_checkable: "الكاش غير قابل للتحقق",
 submitted: "أُرسل للمحمّل", completed: "اكتمل التنزيل", failed: "تعذّر بدء التنزيل",
 waiting_provider: "بانتظار TorBox", needs_selection: "النسخة تحتاج اختيار ملفات",
 provider_ready: "الملفات جاهزة في TorBox", cache_miss: "النسخة الآن خارج الكاش",
 submission_unknown: "تعذّر تأكيد الإرسال. تحقّق من جهازك قبل إعادة الطلب.",
 cancelled: "أُلغي الطلب",
};
const terminal = new Set(["completed", "failed", "cache_miss", "cancelled", "submission_unknown", "needs_selection"]);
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
  };
  throw new Error(errors[result.error] || "تعذّر تنفيذ الطلب على الجهاز.");
 }
 return result;
}

function updateSearchButton() {
 submit.disabled = searching || (shared && !devicePicker.selectedOptions[0]?.dataset.online);
}

devicePicker.addEventListener("change", () => {
 results.replaceChildren();
 status.textContent = "";
 updateSearchButton();
});

async function refreshDevices() {
 if (!telegram?.initData) return;
 try {
  const response = await fetch("/api/devices", {"headers":{"X-Telegram-Init-Data":telegram.initData}});
  if (response.status === 404) return; // Personal installation.
  if (!response.ok) return;
  const {devices} = await response.json();
  if (!Array.isArray(devices)) return;
  shared = true;
  document.querySelector("#devices").hidden = false;
  const previous = devicePicker.value;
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
  if (previous && previous !== devicePicker.value) results.replaceChildren();
  deviceStatus.textContent = devices.length ? "" : "اربط جهازك حتى تبدأ البحث.";
  updateSearchButton();
 } catch {
  if (shared) deviceStatus.textContent = "تعذّر تحديث الأجهزة.";
 }
}

document.querySelector("#pair-device").addEventListener("click", async event => {
 const button = event.currentTarget;
 button.disabled = true;
 try {
  const result = await api("/api/pair-code", {});
  document.querySelector("#pair-code").textContent = result.code.slice(0,5) + "-" + result.code.slice(5);
  const details = document.querySelector("#pair-details");
  details.hidden = false;
  clearTimeout(pairingTimer);
  pairingTimer = setTimeout(() => { details.hidden = true; }, result.expires_in * 1000);
 } catch (error) {
  deviceStatus.textContent = error.message;
 } finally {
  button.disabled = false;
 }
});

refreshDevices();
setInterval(refreshDevices, 5000);

function element(tag, text, className) {
 const node = document.createElement(tag);
 node.textContent = text;
 if (className) node.className = className;
 return node;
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
 receipt.setAttribute("aria-live", "polite");
 button.addEventListener("click", () => {
  confirm.returnValue = "";
  document.querySelector("#chosen").textContent = item.title;
  confirm.showModal();
  confirm.onclose = () => {
   if (confirm.returnValue === "download") download(item, button, receipt);
  };
 });
 card.append(button, " ", receipt);
 return card;
}

async function download(item, button, receipt) {
 button.disabled = true;
 receipt.textContent = "جارٍ إرسال الطلب…";
 try {
  const response = await api("/api/download", {id:item.id, device:item.device, allow_provider_download:item.cache !== "cached"});
  renderReceipt(response, item, button, receipt);
 } catch (error) {
  receipt.textContent = error.message;
  button.disabled = false;
 }
}

function renderReceipt(response, item, button, receipt) {
 receipt.textContent = labels[response.state] || labels.submission_unknown;
 if (response.state === "cache_miss") {
  item.cache = "not_cached";
  button.closest("li").dataset.cache = "not_cached";
  button.closest("li").querySelector(".cache").textContent = labels.not_cached;
  button.disabled = false;
 }
 const attempt = pending.get(item.id) || 0;
 if (!terminal.has(response.state) && response.job_id && attempt < 30) {
  pending.set(item.id, attempt + 1);
  setTimeout(async () => {
   if (!receipt.isConnected) return;
   try {
    renderReceipt(await api("/api/download/" + item.id + (item.device ? "?device=" + encodeURIComponent(item.device) : "")), item, button, receipt);
   } catch {
    receipt.textContent += " · التحديث غير متاح";
   }
  }, 5000);
 } else {
  pending.delete(item.id);
 }
}

form.addEventListener("submit", async event => {
 event.preventDefault();
 results.replaceChildren();
 searching = true;
 updateSearchButton();
 status.textContent = "جارٍ البحث وفحص الكاش…";
 const device = shared ? devicePicker.value : undefined;
 const data = {...Object.fromEntries(new FormData(form)), device};
 try {
  const report = await api("/api/search", data);
  results.replaceChildren(...report.releases.map(item => release({...item, device})));
  status.textContent = report.releases.length
   ? String(report.releases.length) + " إصدار" + (report.partial ? " · بعض المصادر لم تستجب" : "")
   : report.failed ? "مصادر البحث لم تستجب. جرّب مرة ثانية." : "ما حصلنا إصدارات للاسم هذا.";
 } catch (error) {
  status.textContent = error.message;
 } finally {
  searching = false;
  updateSearchButton();
 }
});
