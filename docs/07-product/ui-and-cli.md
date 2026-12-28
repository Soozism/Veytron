# UI و CLI

**هدف این سند:** تعریف سطح فرمان CLI در MVP، رفتار Approval و اصول UI دسکتاپ GPUI در مرحله بعد.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. اصل بنیادی

CLI و UI هر دو Client هستند و فقط از Runtime API استفاده می‌کنند. هیچ‌کدام
منطق Runtime، Policy یا Registry را داخل خودشان کپی نمی‌کنند؛ هر کنش از همان
مسیر اجرا و همان Policy می‌گذرد. به همین دلیل Approval در CLI و UI دقیقاً
یک معنا دارد و Audit هر دو را یکسان ثبت می‌کند.

در MVP فقط CLI وجود دارد. UI دسکتاپ GPUI — همان کتابخانه UI در Veyhost (ADR 0012) — مرحله ۴ نقشه راه است و تا وقتی
CLI گلوگاه واقعی نشده ساخته نمی‌شود.

## ۲. فرمان‌های CLI در MVP

| فرمان | کار |
|---|---|
| `veytron daemon start\|stop\|status` | چرخه عمر Daemon و نمایش وضعیت و نسخه |
| `veytron tool list` | Toolها، Providerها، وضعیت Lifecycle و Health |
| `veytron tool install <package>` | بررسی امضا، نمایش Grantها و نصب با تأیید |
| `veytron tool remove <id>` | حذف Tool و پیشنهاد حذف Secret و داده |
| `veytron capability list` | Capabilityهای Catalog با Side Effect و Provider |
| `veytron run <capability> [--input-file <path>\|--input-stdin]` | اجرای مستقیم از طرف کاربر، از مسیر Policy؛ ورودی روی خط فرمان ممنوع است تا در تاریخچه Shell و فهرست Process ننشیند |
| `veytron schedule list\|add\|remove` | Scheduleها با منطقه زمانی و سیاست اجرای از دست‌رفته |
| `veytron workflow list\|run <id>` | Workflowهای قطعی و اجرای دستی آن‌ها |
| `veytron policy list\|set` | مشاهده و تغییر Policy؛ فقط با کنش مستقیم کاربر |
| `veytron grant list` | Grantهای ماندگار: قاعده‌های Policy و Path Grantها |
| `veytron grant revoke policy <capability> --principal <kind> --confirm` / `grant revoke path <path> --confirm` | لغو Grant ماندگار؛ فقط TTY تعاملی + تأیید + احراز مجدد سیستم‌عامل، با ثبت Audit و Checkpoint. قاعده `ask`/`deny` Grant نیست و از این مسیر لغو نمی‌شود |
| `veytron audit list [--since] [--capability] [--kind] [--limit]` | ژورنال اجرا و تصمیم‌های Policy |
| `veytron audit verify` | راستی‌آزمایی زنجیره Hash و Checkpoint امضاشده؛ دست‌کاری میانی، حذف انتهای زنجیره و حذف Anchor به‌صورت Fail-Closed رد می‌شوند |
| `veytron audit checkpoint --confirm` | Anchor کردن دستی سر زنجیره؛ فقط TTY تعاملی + تأیید + احراز مجدد، چون سر فعلی را همان‌گونه که هست تأیید می‌کند |
| `veytron journal list [--capability] [--state] [--since] [--limit]` | رکوردهای ژورنال اجرا (Intent/Outcome)، جدیدترین اول |
| `veytron events list\|subscribe --subscriber <id> --topic <topic> --publisher <id> [--ack]` | اشتراک رویداد ماندگار با Offset و Ack (At-Least-Once؛ بدون `--ack` رویداد دوباره تحویل داده می‌شود) |
| `veytron events ack --subscriber <id> --topic <topic> --publisher <id> --seq <n>` / `events offsets` | جلو بردن Offset (فقط رو به جلو) و فهرست Offsetهای مشترک‌ها |
| `veytron approval list\|approve\|deny` | درخواست‌های در انتظار و پاسخ به آن‌ها |
| `veytron mcp add\|list\|remove` | مدیریت MCP Serverها؛ افزودن فرمان نیازمند تأیید صریح و Handshake کشف در Sandbox محدود بدون Secret و شبکه است |
| `veytron doctor` | گزارش وضعیت امنیتی و سلامت: Sandbox تنزل‌یافته، Tool و Agent بدون امضا، کهنگی فهرست ابطال، چرخش کلید در انتظار، Store، Agent اصلی و Provider مدل و بودجه منابع |
| `veytron agent list` | Agentهای ثبت‌شده، Agent اصلی فعلی، Binding مدل، مجموعه Capability مجاز، سقف بودجه و حق Delegation |
| `veytron agent add <manifest-or-package>` | ثبت Agent با بررسی امضا و نمایش مجموعه Capability مجاز، سقف بودجه، حق Delegation و Binding مدل؛ نصب، Agent را Agent اصلی نمی‌کند |
| `veytron agent designate main <id>` | تعیین Agent اصلی (Main Agent)؛ فقط TTY تعاملی یا UI با احراز مجدد سیستم‌عامل و ثبت Audit؛ `--none` تعیین را برمی‌دارد |
| `veytron agent remove <id>` | حذف Agent و لغو Delegationهای در حال اجرای آن؛ حذف Agent اصلی یعنی صفر Agent اصلی تا تعیین بعدی کاربر |
| `veytron model list` | Providerها و مدل‌ها با Privacy Class، Locality، هزینه و ویژگی Routing؛ بدون نمایش کلید |
| `veytron model route test` | نمایش خشک (Dry-Run) تصمیم Routing برای یک درخواست نمونه: Provider و مدل مقصد، Privacy Class و برآورد هزینه، بدون ارسال Context حساس |
| `veytron budget show` | بودجه و مصرف Token و هزینه هر Agent و هر زنجیره Principal، شامل Sub-Budgetهای فعال |

قواعد خروجی:

- خروجی انسانی پیش‌فرض خوانا و کوتاه است؛ `--json` برای همه فرمان‌های خواندنی وجود دارد.
- کد خروج معنادار است: صفر موفقیت، ۱ خطای اجرا، ۲ رد Policy، ۳ خطای ورودی، ۴ Daemon
  در دسترس نیست، ۵ انقضای Approval، ۶ Sandbox در دسترس نیست، ۷ Update لازم است.
- خروجی `--json` فیلد `schema_version` دارد و پایداری آن با همان نسخه تعریف می‌شود.
- پیام خطا علت، Capability یا Tool درگیر و قدم بعدی مشخص را می‌گوید؛ Stack Trace خام نمایش داده نمی‌شود.
- Secret هرگز در خروجی، حتی با `--json` و حالت Verbose، چاپ نمی‌شود؛ کلید Provider
  مدل فقط از Prompt امن وارد Keychain می‌شود و هرگز آرگومان خط فرمان نیست.
- `agent designate main` و `agent add` و `agent remove` فرمان تغییردهنده‌اند و بدون
  TTY رد می‌شوند؛ تعیین Agent اصلی علاوه بر آن احراز مجدد سیستم‌عامل می‌خواهد تا
  Agent یا Process هم‌کاربر نتواند خودش را Agent اصلی کند.

## ۳. رفتار Approval

Approval حساس‌ترین سطح تعامل کاربر است و باید تصمیم آگاهانه بسازد، نه کلیک عادتی.

هر درخواست Approval این‌ها را نشان می‌دهد:

- چه کسی می‌خواهد اجرا کند: User، Schedule، Workflow، Agent یا دستگاه Remote با نام آن؛
  برای عمل Agent، زنجیره کامل Principal (`user -> main -> sub -> tool`) با نام هر Agent.
- چه Capability و کدام Provider، با `side_effect` به زبان ساده.
- ورودی مؤثر عمل، خلاصه و بدون Secret؛ مثلاً مسیر فایل یا دامنه مقصد.
- گزینه‌ها: اجازه یک‌بار، اجازه برای این Session، اجازه دائمی برای همین
  Capability و محدوده، یا رد. برای `destructive` گزینه دائمی وجود ندارد.

قواعد ثابت:

- Approval فقط از TTY تعاملی یا UI خود Veytron ممکن است و به Hash درخواست
  (Capability و Provider و ورودی و نسخه Grant و Policy) گره خورده است؛ فرمان
  `approval approve` بدون TTY رد می‌شود تا Agent یا Process هم‌کاربر خودش را تأیید نکند.
- تغییر Policy و ثبت Workflow احراز مجدد سیستم‌عامل می‌خواهد.
- بدون پاسخ در ۱۲۰ ثانیه، درخواست رد می‌شود؛ سکوت هرگز اجازه نیست. برای Schedule
  شبانه، راه درست پیش‌تأیید دامنه‌دار هنگام ثبت Workflow است، نه طولانی‌کردن پنجره.
- گزینه‌ها برای عمل پرریسک دسته‌بندی می‌شوند: تأیید گروهی برای درخواست‌های هم‌خانواده و
  تایپ تأیید برای `destructive`، تا خستگی Approval به کلیک عادتی تبدیل نشود.
- درخواست Elicitation از MCP Server معادل Approval نیست، جدا نمایش داده می‌شود و نام
  Server روی آن است تا با پنجره خود Veytron اشتباه گرفته نشود.
- هر Approval و رد در Audit ثبت می‌شود و کاربر می‌تواند Grant دائمی را هر
  وقت از `veytron grant list` ببیند و لغو کند.
- متن درخواست از داده Tool ساخته نمی‌شود؛ قالب نمایش ثابت و متعلق به Veytron است
  تا محتوای آلوده نتواند کاربر را فریب دهد.
- درخواست Delegation Approval جدا دارد و این‌ها را نشان می‌دهد: Agent والد و
  Sub-Agent مقصد، خلاصه وظیفه، Sub-Budget بریده‌شده از بودجه والد (Token، هزینه،
  گام، زمان)، عمق Delegation، اشتراک مجموعه Capability مجاز، و مدل و Provider
  مقصد با Privacy Class آن. تأیید Delegation تأیید عمل‌های حساس داخل آن نیست و
  هر `write` و بالاتر در هر عمقی Approval جدا می‌خواهد.
- هیچ Agentی نمی‌تواند درخواست خودش یا Sub-Agentهایش را تأیید کند؛ رسیدن به سقف
  بودجه با اعلان و خطای `budget_exceeded` به کاربر گفته می‌شود، نه با ادامه بی‌صدا.

## ۴. اعلان‌ها

- اعلان سیستم‌عامل فقط برای Approval در انتظار، شکست Workflow زمان‌بندی‌شده و
  Tool وارد وضعیت Failed استفاده می‌شود.
- اعلان محتوای حساس ندارد؛ فقط می‌گوید چه چیزی منتظر تصمیم کاربر است.
- ساعت سکوت قابل تنظیم است؛ Approval در ساعت سکوت هم رد پیش‌فرض دارد، نه اجرا.

## ۵. UI دسکتاپ GPUI (مرحله ۴)

کتابخانه UI دسکتاپ GPUI است؛ همان کتابخانه‌ای که Veyhost با آن ساخته شده
(ADR 0012). GPUI چارچوب رابط GPUمحور و Rust بومی تیم Zed است و رابط با کد
Rust و مدل Entity و View ساخته می‌شود؛ زبان نشانه‌گذاری اعلانی جداگانه‌ای
ندارد. پوسته، توکن‌های طراحی و کامپوننت‌های مشترک تا جای ممکن با Veyhost یکی
نگه داشته می‌شوند.

صفحه‌های اصلی، به ترتیب اهمیت روزانه:

1. **وضعیت:** Daemon، Toolها و Health آن‌ها، اجرای در حال انجام و خطاهای اخیر.
2. **Approvalها:** صف درخواست‌ها با همان اطلاعات و گزینه‌های CLI.
3. **ژورنال:** تاریخچه اجرا و تصمیم Policy با فیلتر صدا زننده و Capability و زمان.
4. **Schedule و Workflow:** فهرست، اجرای بعدی، نتیجه آخرین اجرا و اجرای دستی.
5. **Tool و Grant:** نصب، حذف، Grantهای فعال و لغو آن‌ها.
6. **Agent و مدل:** Agentهای ثبت‌شده، تعیین Agent اصلی با احراز مجدد سیستم‌عامل،
   Binding مدل، Providerها با Privacy Class و بودجه و مصرف هر زنجیره Principal.
7. **گزارش‌ها:** خروجی Workflowهای روزانه و تاریخچه آن‌ها.

اصول طراحی:

- جهت بصری پیش از ساخت با کاربر انتخاب می‌شود؛ UI صرفاً کاربردی و زشت پذیرفته نیست.
- UI روی همان Runtime API است و حالت Embedded فقط وقتی مجاز است که از همان
  API عبور کند و منطق Runtime داخل UI نیاید.
- همه کنش‌های حساس UI همان Approval و Audit CLI را دارند؛ میان‌بر دیداری برای
  دور زدن Policy وجود ندارد.
- وضعیت‌های خالی، خطا و بارگذاری برای هر صفحه طراحی می‌شوند، نه فقط حالت موفق.

## ۶. زبان و بومی‌سازی

- اسناد عمومی و پیام‌های انتشار از روز اول انگلیسی هستند.
- رابط کاربر از ابتدا ساختار i18n دارد؛ در MVP فقط انگلیسی عرضه می‌شود و فارسی و
  چیدمان راست‌به‌چپ مرحله بعد است تا دامنه MVP بزرگ نشود.
- زمان‌ها با منطقه زمانی Schedule نمایش داده می‌شوند و نام منطقه زمانی کنار
  آن‌ها می‌آید تا ابهام DST پیش نیاید.
- تاریخ در گزارش‌ها می‌تواند شمسی و میلادی را کنار هم نشان دهد؛ داده ذخیره‌شده
  لحظه UTC به‌همراه نام منطقه زمانی است، نه فقط Offset، تا ترتیب و DST درست بماند.

## ۷. دسترس‌پذیری و صفحه‌کلید

- همه کنش‌های CLI با صفحه‌کلید کامل انجام می‌شوند و Approval با یک کلید تصادفی
  تأیید نمی‌شود؛ تأیید و رد کلید مشخص و متفاوت دارند.
- UI آینده ناوبری کامل صفحه‌کلید، کنتراست کافی و مقیاس فونت سیستم را رعایت می‌کند.
- رنگ تنها حامل معنا نیست؛ وضعیت Tool و تصمیم Policy با متن هم مشخص می‌شوند.

## ۸. معیار پذیرش

1. همه سناریوهای MVP فقط با CLI قابل انجام باشند، بدون ویرایش دستی فایل Config.
2. Approval اطلاعاتی را که §۳ می‌گوید نشان دهد و بدون پاسخ رد شود.
3. خروجی `--json` برای فرمان‌های خواندنی پایدار و دارای `schema_version` باشد.
4. فرمان تغییردهنده و Approval بدون TTY رد شود و ورودی اجرا از فایل یا stdin بیاید، نه خط فرمان.
5. هیچ Secret در خروجی CLI و اعلان دیده نشود؛ کلید Provider مدل هم همین‌طور.
6. کاربر بتواند همه Grantهای دائمی را فهرست و لغو کند.
7. `agent designate main` بدون احراز مجدد سیستم‌عامل رد شود و Approval Delegation
   زنجیره Principal، Sub-Budget و Provider مقصد با Privacy Class را نشان دهد.

## اسناد مرتبط

- [برش عمودی MVP](mvp-vertical-slice.md)
- [نقشه راه و فازها](roadmap-and-phases.md)
- [بسته‌بندی و به‌روزرسانی](packaging-and-update.md)
- [Sandbox و مجوزها](../06-security/sandbox-and-permissions.md)
