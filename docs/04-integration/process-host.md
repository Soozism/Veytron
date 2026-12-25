# Process Host

**هدف این سند:** تعریف اجرای ایزوله و نظارت‌شده فرایندهای Out-of-Process — Tool و MCP Server و Agent خارجی و Provider مدل — روی Windows و Linux و macOS، شامل محدودیت منابع و Restart.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. مسئولیت

Process Host تنها جایی است که فرایند Provider ساخته می‌شود. MCP Server محلی
Stdio و Tool بومی و Agent خارجی (Provider قابلیت `agent.run`) و Provider مدل
مدیریت‌شده (`llm.*`، مثل مدل محلی) هر چهار از همین مسیر اجرا می‌شوند؛ هیچ
بخشی از Runtime مستقیم `Command` اجرا نمی‌کند. Host مالک چرخه عمر Instance
است و Provider Manager مالک وضعیت منطقی آن؛ این دو از مسیر پیام با هم حرف
می‌زنند و وضعیت تکراری نگه نمی‌دارند.

| نوع فرایند | قاعده ایزوله‌سازی |
|---|---|
| Tool بومی و MCP Server محلی | Sandbox و سقف‌های همین سند |
| Agent خارجی | دقیقاً مثل Tool؛ Agent بودن و حتی Agent اصلی بودن هیچ امتیاز Sandboxای نمی‌دهد |
| Provider مدل مدیریت‌شده | مثل Tool، به‌علاوه قواعد بخش ۳٫۱ |

Agent داخلی (Built-in Agent Loop) و آداپتور مدل ابری داخل Runtime فرایند جدا
نیستند و این سند بر آن‌ها اعمال نمی‌شود؛ ولی اگر مدل محلی کاربر بیرون از
Veytron در حال اجرا باشد (مثل Ollamaای که کاربر خودش بالا آورده)، Host مالک
آن نیست و Runtime فقط از مسیر `llm.*` و Policy به آن وصل می‌شود — Host
نباید وانمود کند فرایندی را که نساخته Sandbox کرده است.

In-Process فقط Allowlist داخلی Core است: تبدیل داده خالص و قطعی، بدون IO و شبکه
و Keychain و با سقف اندازه مشخص. Scheduler و Policy کامپوننت Runtime‌اند، نه
Built-in Tool، و نمی‌توانند با این برچسب از سقف ADR عبور کنند. هر چیز دیگر
Out-of-Process یا MCP است و Built-in جدید ADR می‌خواهد. Agent Loop داخلی
استثنای این قاعده نیست، چون Tool نیست: فقط از راه Capability و زیر Policy و
Budget کار می‌کند و IO مستقیم ندارد.

## ۲. راه‌اندازی فرایند

| مورد | قاعده |
|---|---|
| Executable | فقط از Package نصب‌شده در محل فقط‌خواندنی با ACL محدود؛ مسیر دلخواه از Config ممنوع |
| Working Directory | پوشه داده اختصاصی همان Tool |
| Environment | Allowlist صریح: `PATH` حداقلی، `LANG`، متغیرهای اعلامی Manifest؛ بدون Secret |
| Secret | از کانال احرازشده Pipe یا FD ناشناس؛ در Command Line و Environment هرگز |
| Stdin/Stdout | کانال پروتکل؛ Log Tool روی Stderr با سقف بایت و طول رکورد |
| کاربر اجرا | همان کاربر سیستم‌عامل، داخل Sandbox بخش ۳؛ ریسک هم‌کاربر صریح است |

- Argumentها آرایه‌ای پاس داده می‌شوند، نه رشته Shell؛ Shell واسط وجود ندارد.
- Environment ارثی از فرایند والد به Tool نمی‌رسد.
- کل درخت Package شامل مفسر و وابستگی‌ها پیش از هر اجرا با Hash ثبت‌شده تطبیق
  داده می‌شود و محل نصب فقط‌خواندنی است تا بین بررسی و اجرا فایل عوض نشود
  (TOCTOU)؛ ناهماهنگی یعنی عدم اجرا و رویداد Audit.
- کشف MCP هم اجرای کد است: Handshake ثبت در Sandbox محدود، بدون Secret و بدون
  شبکه انجام می‌شود و فرمان Server پیش از اولین اجرا تأیید کاربر می‌خواهد.

## ۳. ایزوله‌سازی بر اساس سیستم‌عامل

| سیستم‌عامل | سازوکار الزامی | تضمین واقعی |
|---|---|---|
| Windows | AppContainer برای Tool شخص ثالث، Job Object برای منابع و کشتن درخت، Named Pipe با ACL | محصورسازی فایل و شبکه با AppContainer؛ Job Object به‌تنهایی هیچ‌کدام را نمی‌دهد |
| Linux | Landlock خط مبنا، Namespace و cgroups v2 هرجا در دسترس باشد | محصورسازی مسیر با Landlock؛ بقیه تقویت‌کننده‌اند |
| macOS | `setrlimit` و Socket با مجوز ۰۷۰۰ | فقط محدودیت منابع؛ **ادعای Sandbox فایل برای باینری دلخواه وجود ندارد** |

- هزینه سازگاری AppContainer صریح است: Toolهای Win32 دلخواه ممکن است بدون
  Capability SID و دسترسی Registry و Named Pipe بشکنند و این در UI نصب گفته می‌شود.
- تنزل سطح ایزوله‌سازی بی‌صدا نیست: برای هر Primitive گمشده سیاست مشخص است؛
  نبود Landlock یا AppContainer برای Tool حساس یعنی رد نصب، برای بقیه هشدار
  صریح و نمایش سطح واقعی در وضعیت Provider و گزارش Doctor. روی توزیع‌هایی که
  User Namespace یا Delegation در cgroups v2 نیست، همین قاعده اعمال می‌شود.
  پروفایل seccomp منبع و نگهدارنده مشخص دارد و پیش‌فرض شکننده برای Runtimeهای
  زبانی نیست.
- خروج شبکه فقط از Egress Proxy نزد Daemon است: Tool نشانی Proxy را می‌گیرد،
  Daemon خودش Resolve و Connect می‌کند و IP مقصد را لحظه اتصال اعتبارسنجی
  می‌کند تا DNS Rebinding و مسابقه بررسی و اتصال ممکن نباشد. پروتکل غیر HTTP
  فقط از SOCKS Proxy همان مسیر می‌گذرد وگرنه رد می‌شود. Allowlist دامنه بدون
  این Proxy ادعای اجرایی ندارد.
- Canonical کردن مسیر و بررسی Grant در SDK تجربه کاربری است، نه محصورسازی؛
  Junction و نام کوتاه ۸٫۳ و ADS و Hardlink در تست‌های ویندوز پوشش داده می‌شوند
  و اجرای واقعی فقط Sandbox کرنلی است.

### ۳٫۱ Agent خارجی و Provider مدل

Agent خارجی:

- Sandbox، Grant مسیر و شبکه، سقف منابع و کانال Secret آن عیناً مثل Tool
  است؛ Manifest Agent (Capabilityهای مجاز، سقف Budget، حق Delegation) سقف
  منطقی Runtime است و جای Sandbox کرنلی را نمی‌گیرد. تعیین Agent به‌عنوان
  Agent اصلی سطح ایزوله‌سازی، Grant یا سقف منابعش را عوض نمی‌کند.
- Agent خارجی کلید مدل و دسترسی مستقیم به Endpoint مدل ندارد؛ فراخوانی مدل
  و Tool و Agent دیگر فقط از راه `capability_request` پروتکل بومی و زیر
  Sub-Budget و Policy اشتراکی انجام می‌شود. شبکه خروجی مستقیم برای Agent
  پیش‌فرض بسته است و فقط با Grant صریح و از Egress Proxy باز می‌شود.
- سقف فرایندی (CPU و حافظه و زمان) را Host اعمال می‌کند و سقف منطقی
  (Token و هزینه و گام و عمق و موازی‌سازی Delegation) را Runtime؛ رسیدن به
  هر کدام Agent Run را متوقف می‌کند و هیچ‌کدام جای دیگری را نمی‌گیرد.
- Crash یا کشته شدن فرایند Agent وسط Run یعنی نتیجه آن Run
  `outcome_unknown` و Agent برای فراخوانی بعدی `agent_unavailable` تا
  Restart موفق؛ Run غیر Idempotent خودکار Replay نمی‌شود، چون ممکن است
  Delegation و اثر جانبی انجام شده باشد. لغو Run، درخت فرایند و
  Delegationهای فرزند را با هم می‌بندد (بخش ۵).

Provider مدل مدیریت‌شده:

- مدل محلی مدیریت‌شده مثل Tool Sandbox می‌شود: فایل‌های وزن مدل فقط‌خواندنی
  و با Grant صریح همان مسیر، پوشه داده جدا، و شبکه خروجی بسته مگر Grant
  صریح. Pinning محلی (Local-only) در Policy یعنی همین فرایند هیچ Egressای
  ندارد و داده به بیرون نمی‌رود.
- Provider مدلی که به API ابری وصل می‌شود فقط از Egress Proxy و فقط به
  Endpoint اعلامی Manifest خودش می‌رسد؛ کلید مدل از کانال احرازشده Pipe یا
  FD ناشناس می‌رسد، نه Environment و نه Command Line، و به هیچ فرایند
  دیگری — از جمله Agent صدا زننده — داده نمی‌شود.
- دسترسی GPU یا شتاب‌دهنده Grant صریح جدا از Grant فایل و شبکه است و هنگام
  نصب به کاربر نشان داده می‌شود؛ نبود آن یعنی اجرای CPU یا
  `model_unavailable`، نه سقوط بی‌صدا به مدل ابری.
- سقف حافظه مدل محلی می‌تواند با تأیید کاربر از پیش‌فرض Tool بالاتر باشد،
  ولی سقف مطلق بخش ۴ و نمایش مصرف واقعی همچنان اعمال می‌شود. Crash یا
  Restart آن فراخوانی در حال اجرا را `outcome_unknown` و Capabilityهای
  `llm.*` آن را تا آماده شدن دوباره `model_unavailable` می‌کند؛ Resolver
  فقط اگر Policy اجازه بدهد سراغ Provider مدل جایگزین می‌رود و جایگزینی در
  ژورنال ثبت می‌شود.

## ۴. محدودیت منابع

مقادیر پیش‌فرض؛ Manifest می‌تواند کمتر بخواهد و کاربر هنگام نصب سقف را تغییر دهد:

| منبع | پیش‌فرض | سقف مطلق |
|---|---|---|
| حافظه RSS | ۲۵۶ MiB | ۲ GiB |
| CPU | ۵۰٪ یک هسته در بازه ۱۰ ثانیه | ۴ هسته |
| زمان اجرای Invocation | Deadline پیش‌فرض ۶۰ ثانیه، انتظار Approval جدا | ۱۰ دقیقه |
| تعداد فرایند فرزند | ۱۶ | ۶۴ |
| حجم پوشه داده Tool | ۱ GiB | ۱۰ GiB |
| نرخ Log روی Stderr | ۶۴ KiB بر ثانیه، رکورد حداکثر ۸ KiB | ۱ MiB بر ثانیه |
| فایل باز هم‌زمان | ۲۵۶ | ۱۰۲۴ |

- این سقف‌ها در هر سیستم‌عامل یکسان قابل اجرا نیستند و جدول قابلیت واقعی هر کدام
  در پیاده‌سازی ثبت و در وضعیت Provider اعلام می‌شود: `setrlimit` مک سقف RSS
  قابل اتکا نمی‌دهد و `RLIMIT_NPROC` به ازای کاربر است نه Tool؛ Job Object
  ویندوز نرخ CPU را با معنای خودش محدود می‌کند و معادل Descriptor یونیکسی ندارد؛
  cgroups بدون Delegation ممکن است در دسترس نباشد.
- عبور از سقف حافظه: فرایند کشته، Provider `failed` با دلیل `resource_limit` و
  رویداد Audit ثبت می‌شود. کشتن فقط برای حافظه و Timeout است.
- سهمیه دیسک با Quota فایل‌سیستم یا حجم جدا اجرا می‌شود، نه بررسی دوره‌ای؛
  رسیدن به سقف خطای روشن به Tool می‌دهد. Stderr به‌صورت Chunk محدود خوانده
  می‌شود تا یک خط غول‌پیکر حافظه را منفجر نکند.
- مصرف واقعی هر Instance در وضعیت Provider دیده می‌شود تا کاربر Provider
  پرمصرف را بشناسد. برای Agent، مصرف فرایندی کنار مصرف Token و هزینه
  Sub-Budget دیده می‌شود تا معلوم باشد توقف از سقف Host بوده یا Budget.

## ۵. توقف و کشتن درخت فرایند

ترتیب توقف مرتب:

1. ارسال `shutdown` پروتکل بومی یا بستن Stdio برای MCP، با مهلت Drain پیش‌فرض ۱۰ ثانیه.
2. سیگنال خاتمه به کل درخت فرایند: Job Object در Windows و Process Group در Unix.
3. بعد از ۵ ثانیه دیگر، کشتن اجباری کل درخت؛ هیچ فرزند یتیمی نباید بماند.
4. جمع‌آوری Exit Code و ثبت در ژورنال اجرا.

کشتن فقط فرایند اصلی ممنوع است؛ معیار پذیرش این سند نبود فرایند باقی‌مانده است.

## ۶. Restart، Backoff و Circuit Breaker

| مورد | مقدار |
|---|---|
| Backoff آغازین | ۱ ثانیه، دوبرابرشونده با Jitter |
| سقف Backoff | ۵ دقیقه |
| Circuit Breaker | ۵ Crash در ۱۰ دقیقه یعنی توقف Restart خودکار |
| بازیابی Breaker | تلاش آزمایشی بعد از ۱۵ دقیقه یا اقدام دستی کاربر |
| Reset شمارنده | ۱۰ دقیقه اجرای سالم پیوسته |

- Crash یعنی خروج غیرمنتظره یا شکست Handshake؛ خروج مرتب در Shutdown، Crash نیست.
- وقتی Breaker باز است، Capabilityهای Provider `unavailable` دیده می‌شوند و
  Resolver سراغ Provider جایگزین می‌رود؛ صف انتظار نامحدود وجود ندارد.
- Restart Storm با سقف هم‌زمان Restart در کل Runtime (۴ فرایند) مهار می‌شود.

## ۷. Health و وضعیت

- Probe سلامت پروتکل بومی هر ۱۵ ثانیه است؛ برای MCP فقط در نسخه‌های Legacy
  Ping معادل آن است و در نسخه‌های جدید زنده بودن از پاسخ درخواست‌ها سنجیده می‌شود.
- وضعیت Instance از State Machine چرخه عمر می‌آید: `starting`، `ready`،
  `degraded`، `stopping`، `failed`، `unavailable`؛ انتقال نامعتبر خطای داخلی است.
- `degraded` یعنی پاسخ می‌دهد ولی خطا یا مصرف بالا دارد؛ Resolver آن را پایین‌تر
  از Provider سالم رتبه‌بندی می‌کند و ورودی‌های امتیاز در ژورنال اجرا ثبت می‌شوند.

## ۸. Log و مشاهده‌پذیری

- Stderr Tool به‌صورت Chunk محدود خوانده، با `provider_id` و `instance_id`
  برچسب و در Log ساخت‌یافته Runtime نوشته می‌شود؛ مازاد نرخ دور ریخته و شمارنده
  آن ثبت می‌شود.
- Secret در Environment نیست تا در Log بنشیند؛ ماسک‌سازی ساخت‌یافته سند Config
  و Secret روی خروجی اعمال می‌شود و تست خودکار دارد.
- هر Start و Stop و Crash و کشتن اجباری یک رکورد Audit با دلیل دارد.

## ۹. معیار پذیرش

- Toolای که فرزند می‌سازد و خودش می‌میرد، هیچ فرایند باقی‌مانده‌ای نگذارد؛
  روی Windows و Linux تست شود.
- Tool بدون Grant شبکه روی Windows با AppContainer و روی Linux با Landlock و
  Namespace نتواند اتصال خروجی بسازد؛ روی macOS این تضمین ادعا نمی‌شود و سطح
  واقعی در Doctor دیده می‌شود. تست پذیرش per-OS است، نه یکسان.
- اتصال به دامنه مجاز فقط از Egress Proxy بگذرد و DNS Rebinding به IP داخلی رد شود.
- Tool مصرف‌کننده حافظه نامحدود در سقف اعلامی کشته شود و Runtime زنده بماند.
- Crash حلقه‌ای ظرف ۱۰ دقیقه به Circuit Breaker برسد و CPU سیستم را اشغال نکند.
- Environment Tool هیچ متغیر ارثی و هیچ Secretی نداشته باشد.
- باینری یا وابستگی دست‌کاری‌شده بعد از نصب اجرا نشود؛ تست تعویض فایل بین بررسی و اجرا.
- Agent خارجی — از جمله Agent اصلی — بدون Grant شبکه نتواند مستقیم به
  Endpoint مدل یا اینترنت وصل شود و کلید مدل در Environment و Command Line
  و حافظه آن نباشد؛ فراخوانی مدلش فقط از `capability_request` بگذرد.
- Crash فرایند Agent وسط Run، Run را `outcome_unknown` و بدون Replay خودکار
  ببندد و هیچ فرزند یا Delegation یتیمی نماند؛ مدل محلی با Pinning محلی
  هیچ Egressای نداشته باشد و نبود GPU به مدل ابری سقوط نکند.

## اسناد مرتبط

- [پروتکل بومی](native-protocol.md)
- [آداپتور MCP](mcp-adapter.md)
- [SDK توسعه‌دهنده Tool](sdk.md)
- [پیکربندی و Secret](../05-data/config-and-secrets.md)
