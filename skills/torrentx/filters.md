# فلاتر البحث

الفلاتر اختيارية، وتُطبّق على النتائج التي أعادتها المصادر قبل حد العرض أو اختيار
مرشحي الفحص. كل الشروط المختلفة تُجمع بـAND، والقيم داخل القائمة بدائل OR.
المخالف والمجهول والملتبس لا يظهرون ضمن النتائج المطابقة. لا يُجري الترشيح فحصًا
ولا يحل رابط ديبرد ولا يبدأ تنزيلًا. اسم النسخة وبيانات المصدر تبقى ادعاءات؛
الفحص اللاحق هو الذي يقرأ المسارات الحقيقية.

## Torrentio

أداة MCP `torrentio_streams` تقبل `filters` بجانب `media_type` و`id` و`providers`
و`limit`. مثال يجمع كاش TorBox وBlu-ray Remux و4K وحجمًا أكبر من 20 GB:

```json
{
  "media_type": "movie",
  "id": "tt123",
  "limit": 10,
  "filters": {
    "cached_only": true,
    "services": ["torbox"],
    "formats": ["remux"],
    "release_sources": ["bluray"],
    "resolutions": [2160],
    "size": {"gt": "20 GB", "lte": "80 GiB"}
  }
}
```

المعرّف مثال لشكل الطلب؛ الإيجنت يحدد معرّف العمل الصحيح. `services` يضيّق
النتائج القادمة من المزوّدين المفعّلين في إعدادك؛ لا ينشئ حسابًا ولا يفعّل
مزوّدًا آخر. `providers` منفصل عنه ويحدد مواقع التورنت ضمن إعداد المصدر.

| الفلتر | المعنى |
| --- | --- |
| `cached_only: true` | روابط ديبرد التي يعلّمها Torrentio بأنها مخزنة فقط؛ يستبعد P2P وروابط التنزيل وحالة الكاش المجهولة |
| `services` | أي من `realdebrid`, `premiumize`, `alldebrid`, `debridlink`, `easydebrid`, `offcloud`, `torbox`, `putio`, `highway` |
| `transports` | `debrid` أو `p2p`؛ يمكن إغفاله لترك النوعين متاحين |
| `formats` | نوع الإصدار مثل `remux`, `bluray`, `webdl`, `webrip`, `hdtv` |
| `release_sources` | مصدر النسخة مستقلًا عن نوع الإصدار: `bluray`, `web`, `hdtv`, `dvd` |
| `resolutions` | ارتفاع مثل 1080 أو 2160؛ قائمة القيم المقبولة تظهر في مخطط الأداة |
| `codecs` | `h264`, `hevc`, `av1`, `vp9`, `mpeg2`, `xvid` |
| `audio_languages`, `subtitle_languages` | وجود أي لغة من القائمة وفق ادعاءات الوسم؛ رموز مثل `ja`, `en`, `ar` |
| `coverage` | ادعاء حلقة أو حزمة: `single_episode`, `episode_batch`, `season_pack`, `multi_season_pack`, `complete_claim` |
| `size` | نطاق الحجم الموضح أدناه |
| `min_size_bytes`, `max_size_bytes` | الحدود القديمة الشاملة بالبايت؛ تُجمع مع `size` ولا تتجاوزها |
| `min_seeders` | حد أدنى للسييدرز المبلغ عنهم؛ قد لا يكون مفيدًا للنسخة السحابية الجاهزة |
| `reject_formats` | أنواع مرفوضة؛ الافتراضي يرفض `cam`, `telesync`, `telecine`, `screener` |

**الكاش فقط ليس اختبار جاهزية حيًا.** Torrentio قد يستعمل معرفة مؤقتة، خصوصًا
مع Real-Debrid؛ العلامة قد تصبح قديمة. لا نفتح رابطًا أثناء البحث لتجربة الكاش.
`inspect_stream` أو `play` أو `download` يستعمل معرّف النسخة التي اختارها الإيجنت،
ويظل `allow_provider_download` مطلوبًا صراحة لأن حل الرابط قد يضيف تورنتًا لدى
المزوّد. بدون حساب، لن تنتج روابط P2P نتيجة مطابقة لفلتر الكاش فقط. راجع
[توضيح مطوّر Torrentio](https://github.com/TheBeastLT/torrentio-scraper/issues/305)
و[دليل الربط](torrentio.md).

لا نجمع الترتيب والترشيح: النسخة المخالفة لا تعود بسبب حجمها أو سييدرزها أو
علامة الكاش. يُحفظ ترتيب النتائج الباقية من المصدر ليختار الإيجنت منها. لا
تُسجل `stream_id` للنتائج المخالفة أو الزائدة عن حد العرض.

## البحث الأصلي وfind

في `search` و`find`، يوضع نفس قسم الفلاتر المشتركة داخل `analysis.filters`:

```json
{
  "search": {"query": "عنوان العمل", "category": "movies"},
  "analysis": {
    "target": {"title": "عنوان العمل"},
    "filters": {
      "release_sources": ["bluray"],
      "size": {"gt": "20 GB"}
    }
  }
}
```

إضافة `formats: ["remux"]` تجعله شرط Blu-ray **و** Remux. `release_sources`
بمفرده يقبل ترميز Blu-ray وإصدار Blu-ray Remux؛ كلمة Remux وحدها لا تثبت Blu-ray.
حقول `cached_only` و`services` و`transports` تخص Torrentio فقط.

تبقى `analysis.constraints` واجهة التقييم القديمة: تُرجع المطابق والمخالف
والمجهول مع الأسباب. `analysis.filters` يضيف قيودًا ويرجع المطابق فقط، وتتجمع
قيوده مع `constraints`؛ لا يُضعفها. تعمل `preferences` على ترتيب الباقي فقط.

تقبل `analysis.preferences` أسماء مجموعات مفضلة بالترتيب في `release_groups`، وخياري
`prefer_dv_with_hdr10` و`prefer_lossless_audio`. تُحسب هذه التفضيلات من أسماء الإصدارات.
إشارة Dolby Vision مع HDR10 أو HDR10+ تتطلب ظهورهما في اسم واحد. وإشارة الصوت تعتمد
على ذكر TrueHD أو DTS-HD MA أو FLAC. الفحص هو مصدر المواصفات الفعلية للملف.

## الحجم والمجهول

| المشغّل | المقارنة |
| --- | --- |
| `gt` | أكبر من، باستثناء الحد نفسه |
| `gte` | أكبر من أو يساوي |
| `lt` | أصغر من، باستثناء الحد نفسه |
| `lte` | أصغر من أو يساوي |

القيمة عدد صحيح بالبايت، أو نص بوحدة صريحة مثل `20 GB`, `20 GiB`, `1.5 MiB`.
`GB` عشرية (1,000,000,000)، و`GiB` ثنائية (1,073,741,824). يقبل النص حتى ست
منازل عشرية، ويحوّل إلى بايتات صحيحة بالتقريب للأسفل. تُرفض الوحدات غير المعروفة
والنطاقات الفارغة والمتناقضة قبل البحث.

البحث الأصلي يستخدم **حجم التورنت الكامل** المبلغ عنه، لا حجم حلقة مختارة.
Torrentio يستخدم **حجم ملف البث المبلغ عنه**. إن توفر `videoSize` نحفظه كادعاء
بايتات صحيح؛ وإلا فحجم العرض مقرب. Torrentio يعرض وحدات ثنائية بعناوين GB/MB
ويقرّبها إلى منزلتين؛ نحفظ `size_bytes_range` بدل اختلاق رقم دقيق. إذا تداخل
النطاق مع حدك تُعد النتيجة مجهولة، وتُستبعد من الترشيح الصارم. راجع
[تنفيذ تنسيق الحجم الأصلي](https://github.com/TheBeastLT/torrentio-scraper/blob/master/addon/lib/streamInfo.js).

## تفسير النتيجة

`filter_summary` يعرض `input`, `matched`, `uncertain`, `excluded`, `returned`.
`matched` قبل حد العرض، و`returned` بعده. `limited` في Torrentio يبين وجود
مطابقات إضافية تتجاوز `limit`. كل نتيجة مطابقة تحمل أسباب `filter_evaluations`؛
المطابقة لا تثبت أصالة المصدر ولا أن الحجم الأكبر يعني جودة أفضل.
