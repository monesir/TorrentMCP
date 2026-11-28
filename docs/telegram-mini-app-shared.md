# Telegram Mini App المشتركة

يفتح المستخدم زر «ابحث عن فيلم» في البوت الحالي. يظهر خيار «اربط جهاز». يولّد التطبيق رمزًا لمرة واحدة صالحًا لخمس دقائق، ويدخله المستخدم على جهاز التنزيل. بعد الاقتران يختار الجهاز، ثم يبحث ويشاهد الإصدارات وحالة كاش TorBox ويؤكد تنزيل الإصدار الذي اختاره.

## عنوان واحد لكل المستخدمين

يشغّل مسؤول الخدمة البوابة على عنوان HTTPS واحد. تستقبل البوابة هوية Telegram الموقّعة وتحفظ ملكية الأجهزة والطلبات. كل جهاز يتصل بالبوابة عبر HTTPS صادر ويتسلم طلباته. يجري البحث وفحص الكاش والتنزيل عليه باستخدام إعداداته المحلية. ملف اقتران الجهاز يحتوي رمز جهاز خاص به. توكن البوت يبقى عند البوابة، ومفتاح TorBox يبقى عند TorrentX على جهاز صاحبه.

تحتاج البوابة وموصل الجهاز إلى Python 3.11 أو أحدث وaiohttp 3. البوابة تسمع افتراضيًا على 127.0.0.1:8768. شغّل عملية واحدة لكل ملف حالة، وحدد TORRENTX_TELEGRAM_BOT_TOKEN في بيئة البوابة.

~~~powershell
python -B scripts/telegram-mini-app-shared.py --state shared-mini.sqlite
~~~

أمامها بروكسي HTTPS على النطاق المشترك، أو مرّر --cert و--key لتشغيل TLS مباشرة. تحقّق من فتح صفحة التطبيق من الهاتف قبل ضبط زر البوت الافتراضي. نفّذ الأمر التالي مرة واحدة باستخدام توكن البوت نفسه:

~~~powershell
python -B scripts/telegram-mini-app-shared.py --register-menu --origin https://mini.example.com
~~~

## اقتران جهاز

خذ الرمز من زر «اربط جهاز» داخل الـMini App. شغّل الموصل على الجهاز الذي ينفّذ التنزيل وأدخل الرمز عند الطلب:

~~~powershell
python -B scripts/telegram-mini-app-device.py --origin https://mini.example.com --trx 'C:\Tools\TorrentX\torrentx.exe' --state 'C:\Tools\TorrentX\mini-device.json' --pair --name 'جهازي'
~~~

يستمر الموصل في استقبال الطلبات. لتشغيله مرة أخرى استخدم خيارات الجهاز نفسها واحذف --pair. يظهر الجهاز غير متصل إذا توقف الموصل. يثبت المسار الاختياري --output-dir مجلد تنزيل هذا الجهاز. استخدم --download-client aria2 على الجهاز الذي يعمل في الخلفية إذا كان aria2 مثبتًا؛ عند ترك الخيار يستخدم الموصل إعداد TorrentX المعتاد.

يحفظ الجهاز المرجع الأصلي للإصدار ويربطه بمعرّف الاختيار. تعيد البوابة نفس الطلب إذا تكرر الإرسال من الواجهة. لا تعيد تسليم طلب تنزيل استلمه الجهاز إذا انقطع الاتصال قبل وصول النتيجة. حالة «أُرسل للمحمّل» منفصلة عن «اكتمل التنزيل». كل حساب يرى أجهزته وطلباته فقط. يمكن فك اقتران الجهاز عبر DELETE /api/devices/{id} بهوية الحساب الموقّعة.

## التحقق

يشغّل scripts/verify-telegram-mini-app-shared.py حسابين وجهازين عبر HTTPS بشهادة اختبار. الخيار --trx يفحص البحث وكاش TorBox عبر TorrentX الفعلي. الخيار --download-fixture يرسل مقطعًا تجريبيًا مرخصًا إلى المحمّل الفعلي ويتحقق من بصمته. الاختبار التجريبي للتنزيل لا يضيف تورنتًا إلى TorBox.

## نشر بوابة TorrentX

عنوان البوابة هو https://torrentx.onsiyan.com. ملفات systemd وNginx ومواصفات تبعية Python موجودة في `deploy/telegram-mini-app`. مسار الإصدار النشط هو `/opt/torrentx-mini-app/current` ويشير إلى إصدار تحت `/opt/torrentx-mini-app/releases`. يحتوي الإصدار على `scripts/telegram-mini-app-shared.py` و`scripts/telegram_mini_app.py` و`web/telegram-mini-app`، وتوضع تبعيات Python في `deps`. البوابة وحدها تعمل أيضًا على Python 3.10 مع SQLite 3.35 أو أحدث. يظل Python 3.11 الحد الأدنى لموصل الجهاز.

يقرأ systemd توكن البوت من `/etc/torrentx-mini-app/bot.env` بصلاحية قراءة للمالك root، ويحفظ قاعدة البيانات في `/var/lib/torrentx-mini-app`. يخدم Nginx شهادة Let's Encrypt، ويحوّل HTTP إلى HTTPS، ويبقي مسار التحقق `/.well-known/acme-challenge/` متاحًا لتجديد الشهادة عبر Certbot. يستقبل تطبيق البوابة الطلبات على واجهة loopback.

بعد تثبيت الإصدار، تحقّق من وصول الصفحة وملفاتها على HTTPS ومن استجابة `/api/devices` بالرمز 401 عند غياب هوية Telegram. تحقّق من قيمة `getChatMenuButton` بعد تحديث الزر؛ يعرض Telegram زرًا خاصًا بالمحادثة إذا وُجد. يمكن ضبط الزر الافتراضي من BotFather عبر `/setmenubutton`.
