# برش عمودی MVP

**هدف این سند:** تعریف دقیق اولین نسخه قابل استفاده Veytron، هفته‌به‌هفته، با معیار خروج هر هفته.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. تعریف محصول در یک جمله

Veytron یک Runtime محلی است که در آن **Agent اصلی (Main Agent) تعیین‌شده توسط
کاربر**، Agentها و مدل‌ها و Toolها را زیر Policy و Audit هماهنگ می‌کند و اجرای
قطعی بدون هیچ Agentی همچنان کامل کار می‌کند. هیچ Agent هسته‌ای داخلی وجود ندارد:
کاربر Agentها را ثبت می‌کند و حداکثر یکی را Agent اصلی تعیین می‌کند. MVP باید
همین جمله را روی ماشین واقعی کاربر، با کار واقعی روزانه، ثابت کند؛ نه بیشتر.

## ۲. دامنه MVP

### داخل دامنه

- Daemon و CLI با Windows به‌عنوان پلتفرم اصلی؛ Linux با Sandbox فقط Landlock در MVP؛ macOS خارج از MVP.
- آداپتور MCP با `rmcp` فقط برای Serverهای stdio محلی؛ OAuth و Server راه دور به مرحله بعد موکول است.
- یک Tool بومی Long-lived و Event‌محور: Activity Tracker که فقط نام برنامه و مدت
  تمرکز را ثبت می‌کند؛ عنوان پنجره پیش‌فرض ثبت نمی‌شود و Opt-in جدا می‌خواهد،
  نگهداری داده فعالیت ۳۰ روز و فقط محلی است. روی Wayland دسترسی به پنجره فعال
  وجود ندارد و Fallback آن Portal یا ثبت دستی جلسه است؛ API هر سیستم‌عامل جدا مشخص می‌شود.
- یک Workflow قطعی واقعی: پایان جلسه کاری ← گزارش روزانه.
- Scheduler با منطقه زمانی IANA و سیاست اجرای از دست‌رفته.
- SQLite تنها (rusqlite، WAL)؛ فایل برای Blob با Hash محتوا.
- Policy با `allow|ask|deny` و Audit Journal از روز اول.
- نصب امضاشده و Update با Rollback در سطح پایه.
- Agent Registry و تعیین Agent اصلی: ثبت چند Agent با Manifest (Binding مدل، ارجاع
  System Prompt، مجموعه Capability مجاز، سقف بودجه، حق Delegation) و تعیین حداکثر
  یک Agent اصلی فقط با کنش تعاملی کاربر و احراز مجدد سیستم‌عامل، با Audit؛ صفر
  Agent اصلی یعنی Runtime قطعی کامل و بدون افت کار می‌کند.
- یک Agent Loop داخلی که Agent ثبت‌شده را به‌عنوان Provider قابلیت `agent.run`
  اجرا می‌کند و فقط از مسیر Policy و Catalog و `llm.*` عمل می‌کند؛ Delegation به
  یک Sub-Agent با Sub-Budget بریده‌شده از بودجه والد، سقف عمق ۳، تشخیص چرخه و
  سقف Delegation موازی؛ زنجیره Principal در ژورنال.
- قابلیت `llm.chat` با دو Provider: یک Provider ابری سازگار با OpenAI و Ollama
  محلی؛ Routing قطعی و ثبت‌شده، Privacy Class و Pinning فقط‌محلی، کلید Provider
  فقط در Keychain و هرگز در Context، حسابداری Token و هزینه به ازای زنجیره Principal.
- چهار Crate از روز اول: `veytron-core`، `veytron-runtime`، `veytron-sdk`، `veytron-cli` به‌صورت lib+bin.

### خارج از دامنه

UI دسکتاپ GPUI، موبایل، Server و Sync و Remote، DuckDB، Knowledge Graph، NATS،
تشخیص چهره، موتور Workflow پایدار عمومی، Marketplace، Process Agent خارجی،
قابلیت‌های `llm.embed` و `llm.vision` و `llm.transcribe`، Agent جایگزین
(Fallback) و Delegation عمیق‌تر از سناریوی پذیرش. هر کدام فقط با نیاز
اندازه‌گیری‌شده و طبق نقشه راه وارد می‌شوند.

## ۳. سناریوی پذیرش اصلی

کاربر صبح Daemon را روشن می‌کند. Activity Tracker رویداد جلسه کاری تولید می‌کند.
ساعت ۱۸:۰۰ Scheduler Workflow گزارش روزانه را اجرا می‌کند: داده فعالیت از Tool
بومی خوانده می‌شود، یک MCP Tool موجود stdio از مسیر Policy صدا زده می‌شود و گزارش
در پوشه مشخص نوشته می‌شود. هر قدم در Audit با `correlation_id` دیده می‌شود. گام
نوشتن هنگام ثبت Workflow توسط کاربر با مسیر و دامنه مشخص یک‌بار تأیید شده است، پس
اجرای زمان‌بندی‌شده بدون حضور کاربر داخل همان دامنه انجام می‌شود و هر انحراف از
دامنه دوباره Approval می‌خواهد.

### سناریوی پذیرش Agent و Delegation

کاربر دو Agent ثبت می‌کند (مثلاً یک Agent هماهنگ‌کننده با مدل ابری و یک Sub-Agent
خلاصه‌ساز با Ollama محلی و Pinning فقط‌محلی) و اولی را با احراز مجدد سیستم‌عامل
Agent اصلی تعیین می‌کند. درخواست کاربر به Agent اصلی می‌رسد؛ Agent اصلی خواندن
داده فعالیت را به Sub-Agent با Sub-Budget مشخص Delegation می‌کند، نتیجه را
می‌گیرد و نوشتن گزارش را پیشنهاد می‌دهد که Approval کاربر می‌خواهد. کل زنجیره
`user -> main -> sub -> tool` با مصرف Token و هزینه در Audit دیده می‌شود.
رسیدن Sub-Agent به سقف بودجه `budget_exceeded` می‌دهد و هیچ Contextای از
Sub-Agent فقط‌محلی به Provider ابری نمی‌رود. سپس کاربر تعیین Agent اصلی را برمی‌دارد
و سناریوی قطعی بالا بدون هیچ Agentی دوباره کامل اجرا می‌شود؛ نبود Agent اصلی
Workflow و Schedule را متوقف نمی‌کند.

## ۴. برنامه هفته‌به‌هفته

برنامه برای یک توسعه‌دهنده پاره‌وقت **۱۴ هفته** است، نه شش هفته؛ Sandbox و OAuth و
Packaging امضاشده هر کدام چند هفته‌اند و فشردن آن‌ها در شش هفته یعنی حذف بی‌صدای
کیفیت. OAuth از MVP حذف و Sandbox لینوکس به Landlock محدود شده است تا برنامه واقعی بماند.

اثر دامنه v3.2 صادقانه گفته می‌شود: Agent Registry و تعیین Agent اصلی، Agent Loop
داخلی، `llm.chat` با دو Provider و Delegation به یک Sub-Agent **دو هفته** به
برنامه ۱۲ هفته‌ای v3.1 اضافه می‌کند و جمع را به ۱۴ هفته می‌رساند. نگه داشتن سقف
۱۲ هفته فقط با معامله دامنه ممکن است، مثلاً حذف Activity Tracker بومی یا بسته
Linux از MVP؛ هر دو به سناریوی قطعی یا پلتفرم آسیب می‌زنند، پس در Baseline
پذیرفته نشده‌اند و فشردن بی‌صدای هفته‌های Agent و Packaging هم ممنوع است.

### هفته ۰ — نام و تدارک

- بررسی نهایی نام در GitHub و crates.io و دامنه و جست‌وجوی سریع علامت تجاری، پیش از ساخت Repository.
- شروع تدارک گواهی امضای ویندوز و حساب توسعه‌دهنده Apple برای Notarization، چون زمان
  صدور و اعتبار SmartScreen از کنترل پروژه خارج است.

**معیار خروج:** نام قفل یا جایگزین انتخاب شده و مسیر گواهی‌ها آغاز شده است.

### هفته‌های ۱ تا ۲ — اسکلت و قراردادها

- Cargo Workspace با چهار Crate و دروازه‌های `fmt`، `clippy -D warnings`، `cargo test --locked`، `cargo deny`، `cargo audit`.
- تایپ‌های دامنه در `veytron-core`: Capability، Descriptor، Side Effect، Idempotency، خطاها.
- پروتکل بومی: Length-Delimited JSON با فریم حداکثر ۱۶ MiB و مذاکره نسخه در Handshake.
- SQLite و Migration نسخه‌دار؛ ژورنال اجرا و Audit از همین هفته وجود دارد.

**معیار خروج:** Daemon بالا می‌آید، CLI وضعیت را نشان می‌دهد، تست قراردادها سبز است
و شروع سرد Daemon حداکثر ۳۰۰ میلی‌ثانیه اندازه‌گیری می‌شود.

### هفته‌های ۳ تا ۴ — Registry، Policy و اجرای Built-in

- Registry به‌عنوان منبع حقیقت در SQLite با Snapshot نسخه‌دار در حافظه؛ Catalog مشتق از آن.
  Agent Registry و `main_agent_id` هم از همین هفته در Schema هستند، حتی اگر Agent Loop بعداً بیاید.
- لایه Policy با ماتریس پیش‌فرض Side Effect × صدا زننده و Approval در CLI.
- Executor با Deadline و Cancellation و ثبت کامل در ژورنال.
- چند Built-in خالص تبدیل داده برای اثبات مسیر اجرا.

**معیار خروج:** اجرای Capability از CLI با تصمیم Policy و رکورد Audit کامل انجام
می‌شود و تلاش Agent فرضی برای عمل `write` بدون Approval رد می‌شود؛ تعیین Agent
اصلی بدون احراز مجدد سیستم‌عامل رد می‌شود.

### هفته‌های ۵ تا ۶ — Process Host و Tool بومی

- اجرای Tool بیرونی با Sandbox واقعی per-OS (AppContainer در Windows و Landlock در
  Linux)، Egress Proxy، سقف منابع، کشتن درخت Process و Restart با Backoff.
- Grant مسیر و شبکه؛ پیش‌فرض بدون شبکه و بدون مسیر.
- Activity Tracker به‌عنوان Tool بومی Long-lived با Event جلسه کاری.
- تحویل Event: Durable با Offset در SQLite و Replay پس از Restart؛ Ephemeral با صف محدود.

**معیار خروج:** Activity Tracker یک روز کاری کامل بدون Restart دستی کار می‌کند،
Crash آن Daemon را نمی‌اندازد و رویدادهای Durable پس از Restart دوباره تحویل می‌شوند.

### هفته‌های ۷ تا ۸ — آداپتور MCP

- اتصال به MCP Server موجود با `rmcp`؛ نگاشت Tool به Capability و Resource به `resource.read`.
- Sampling پیش‌فرض deny؛ Elicitation از کانال Approval خود Veytron.
- نرمال‌سازی خطا، Timeout و Cancellation به کاتالوگ خطای Veytron.
- فقط Serverهای stdio؛ OAuth موکول است. نسخه پروتکل MCP قفل و جدول قابلیت هر نسخه مشخص است.

**معیار خروج:** دست‌کم دو MCP Server واقعی شخص ثالث از مسیر Policy اجرا می‌شوند
و خروجی آلوده حاوی دستور جعلی نمی‌تواند عمل حساس بدون Approval بسازد.

### هفته‌های ۹ تا ۱۰ — Scheduler و Workflow قطعی

- Schedule با منطقه زمانی IANA، قواعد DST و سیاست `skip|run_once|run_all_capped`
  برای اجرای از دست‌رفته هنگام خواب سیستم.
- Workflow به‌صورت فهرست گام قطعی با ژورنال؛ هر گام Idempotency Key دارد.
- Workflow گزارش روزانه سرتاسری: Activity + MCP Tool + نوشتن گزارش.

**معیار خروج:** گزارش روزانه سه روز پیاپی سر ساعت و بدون دخالت دستی تولید می‌شود؛
خواب و بیداری لپ‌تاپ باعث اجرای تکراری یا گم‌شدن گزارش نمی‌شود.

### هفته‌های ۱۱ تا ۱۲ — Agent، مدل و Delegation

- Agent Registry و فرمان‌های `agent list|add|remove` و `agent designate main` با
  احراز مجدد سیستم‌عامل و Audit؛ یک Agent Loop داخلی به‌عنوان Provider `agent.run`.
- `llm.chat` با دو Provider (ابری سازگار با OpenAI و Ollama)، Routing قطعی و
  ثبت‌شده، Privacy Class و Pinning فقط‌محلی، کلید فقط در Keychain، فرمان‌های
  `model list` و `model route test` و `budget show`.
- Delegation به یک Sub-Agent با Sub-Budget، اشتراک Grant، سقف عمق ۳، تشخیص چرخه،
  سقف موازی و حسابداری هزینه به ازای زنجیره Principal؛ Approval جدا برای Delegation
  و برای عمل حساس داخل آن.
- تست Prompt Injection از خروجی Sub-Agent و مدل و تست نبود Agent اصلی روی سناریوی قطعی.

**معیار خروج:** سناریوی پذیرش Agent و Delegation (§۳) سرتاسری اجرا می‌شود؛ Agent
اصلی نمی‌تواند Policy را عوض کند، خودش را تعیین کند، Workflow ثبت کند یا عمل
خودش را تأیید کند و حذف تعیین آن سناریوی قطعی را متوقف نمی‌کند.

### هفته‌های ۱۳ تا ۱۴ — بسته‌بندی، سخت‌سازی و انتشار داخلی

- Installer امضاشده MSI در Windows و بسته Linux، Update کناربه‌کنار با Rollback، بررسی امضای Tool.
- تست پذیرش سرتاسری هر دو سناریوی §۳ (قطعی بدون Agent و Agent با Delegation) روی ماشین واقعی کاربر، نه فقط CI.
- README و اسناد عمومی انگلیسی و LICENSE آپاچی ۲٫۰؛ نام در هفته ۰ قفل شده است.
- اندازه‌گیری بودجه‌های عملکرد و ثبت نتیجه در گزارش انتشار.

**معیار خروج:** نصب تمیز روی ماشین بدون ابزار توسعه، اجرای سناریوی اصلی و
Update و Rollback موفق، هر سه با سند و لاگ قابل ارائه.

## ۵. بودجه‌های عملکرد MVP

روش اندازه‌گیری: RSS پس از گرم‌شدن و ۱۰ دقیقه Idle روی سخت‌افزار مرجع مشخص هر پلتفرم؛
CPU یعنی درصد یک هسته در پنجره ۱۰ دقیقه‌ای؛ شروع سرد از اجرای فرایند تا پذیرش اولین
درخواست، بدون Toolهای Long-Lived؛ p95 روی دست‌کم ۱۰۰۰ فراخوانی. بودجه هر پلتفرم جدا
گزارش می‌شود و در CI فقط Benchmark نسبی و تشخیص پسرفت آماری ملاک است، نه آستانه مطلق
روی Runner اشتراکی.

| شاخص | سقف |
|---|---|
| RSS در حالت Idle | ۶۰ MiB |
| CPU در حالت Idle | کمتر از ۰٫۵٪ |
| شروع سرد Daemon | ۳۰۰ میلی‌ثانیه |
| سربار فراخوانی Capability محلی | p95 حداکثر ۵ میلی‌ثانیه |
| توزیع Event | p95 حداکثر ۱۰ میلی‌ثانیه |
| حجم باینری Daemon+CLI | ۴۰ MiB |

## ۶. معیار ادامه یا توقف

- ادامه: کاربر دو هفته پیاپی هر روز از MVP استفاده کند و گزارش روزانه بدون
  دخالت دستی تولید شود؛ دست‌کم چند کاربر خارجی هر دو سناریوی پذیرش را کامل اجرا
  کنند، نه فقط نصب کنند؛ فعال‌سازی ملاک است، نه دانلود.
- بازطراحی: قرارداد Capability یا پروتکل بومی در برخورد با Tool واقعی نیازمند
  تغییر شکننده شود؛ در این صورت قبل از افزودن قابلیت، قرارداد اصلاح می‌شود.
- توقف/چرخش: پس از چهارده هفته سناریوی اصلی روی ماشین واقعی پایدار نباشد یا
  استفاده روزانه شکل نگیرد؛ در این صورت دامنه کوچک‌تر می‌شود، نه بزرگ‌تر.

## ۷. ریسک‌های اصلی MVP

| ریسک | مهار |
|---|---|
| بزرگ شدن دامنه در میانه راه | فهرست «خارج از دامنه» §۲ و دروازه ورود نقشه راه |
| ناسازگاری MCP Serverهای واقعی | تست با دو Server واقعی از هفته‌های MCP، نه در پایان |
| Sandbox ناقص روی یک پلتفرم | سیاست تنزل‌یافته per-Primitive و برچسب صریح سطح واقعی Sandbox |
| خستگی از Approvalهای زیاد | Grant محدود و Approval دائمی برای Capability مشخص |
| مصرف باتری Activity Tracker | بودجه Idle و اندازه‌گیری روزانه در هفته‌های Process Host و Workflow |
| هزینه و نشت Context به Provider مدل | سقف بودجه و Sub-Budget، Privacy Class، Pinning فقط‌محلی و نمایش مقصد Routing |
| Agent اصلی آلوده یا خطاکار | Grant دامنه‌دار، اشتراک Grant Sub-Agent، Approval عمل حساس و حذف فوری تعیین توسط کاربر |

## اسناد مرتبط

- [نقشه راه و فازها](roadmap-and-phases.md)
- [UI و CLI](ui-and-cli.md)
- [بسته‌بندی و به‌روزرسانی](packaging-and-update.md)
- [مدل تهدید](../06-security/threat-model.md)
