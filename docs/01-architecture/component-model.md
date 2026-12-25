# مدل کامپوننت‌ها

**هدف این سند:** تعریف کامپوننت‌های Runtime، مسئولیت هر کدام و قواعد وابستگی میان آن‌ها.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. نمای کامپوننت‌ها

```text
CLI / UI آینده
      │ Runtime API
┌─────▼───────────────────────────────────────────────┐
│ Executor ── Policy ── Audit Journal                 │
│    │         (Delegation Guard: زیربودجه/عمق/چرخه)  │
│ Resolver ── Registry ── Agent Registry ── Catalog   │
│    │           │              │                     │
│ Provider Manager (Actor) ── Lifecycle · Health      │
│    │                                                │
│ Hostها: Built-in · Process Host · MCP Adapter       │
│         Agent Loop داخلی · Agent خارجی (Sandbox)    │
│ Providerهای llm.* : ابری · Ollama محلی · دیگران     │
│ Scheduler · Event Bus · Workflow Runner             │
│ Store: SQLite (WAL) · Blob Files                    │
└─────────────────────────────────────────────────────┘
```

## ۲. مسئولیت کامپوننت‌ها

| کامپوننت | مسئولیت | صریحاً انجام نمی‌دهد |
|---|---|---|
| Executor | ارکستراسیون مسیر یگانه اجرا، Deadline، Cancellation و ژورنال intent/outcome | تصمیم Policy و امتیازدهی Provider؛ آن‌ها را از Policy و Resolver می‌گیرد |
| Policy | allow/ask/deny بر اساس Capability و Principal و دامنه ورودی | اجرا و نگهداری Secret |
| Audit Journal | ثبت Append-only و Tamper-Evident تصمیم و نتیجه با Checkpoint امضاشده | ویرایش رکورد گذشته؛ حذف فقط با Tombstone و Anchor |
| Registry | منبع حقیقت Descriptorها با Snapshot نسخه‌دار | اجرا و مدیریت Instance |
| Agent Registry | منبع حقیقت Agentهای ثبت‌شده (Manifest: شناسه، نام نمایشی، Model Binding، ارجاع System Prompt، Capabilityهای مجاز، سقف بودجه، حقوق واگذاری) و تعیین یگانه `main_agent_id` | اجرای Agent و تعیین Agent اصلی؛ تعیین فقط کاربر + OS re-auth است و این کامپوننت فقط آن را ثبت و Audit می‌کند |
| Catalog | مدل خواندنی مشتق با نمای جدا به ازای Principal؛ برای Agent اصلی شامل Agentهای دیگر (`agent.run`)، Toolها و Capabilityهای مدل (`llm.*`) | منبع حقیقت بودن |
| Resolver | انتخاب Provider با ورودی‌های ثبت‌شده و Tie-break قطعی؛ برای `llm.*` مسیریابی قطعی بر اساس Trait اعلام‌شده (Context، Modality، هزینه، تأخیر، Locality/کلاس حریم خصوصی) و ثبت تصمیم | اجرای Capability |
| Delegation Guard (زیر Executor) | بریدن زیربودجه (توکن/هزینه/گام/زمان) از بودجه واگذارکننده، سقف عمق ۳، تشخیص چرخه، سقف واگذاری موازی و ساخت زنجیره Principal | تصمیم Policy؛ آن را از Policy می‌گیرد و هرگز سست نمی‌کند |
| Agent Loop داخلی | اجرای Agent ثبت‌شده به‌عنوان Provider قابلیت `agent.run` (ورودی: وظیفه + ارجاع Context، خروجی: نتیجه + Artifact) با مدل متصل یا فراخوانی `llm.*` | دسترسی مستقیم به Tool، فایل یا شبکه؛ هر اقدام فقط از مسیر Executor و Policy |
| Provider مدل (`llm.*`) | ارائه `llm.chat`، `llm.embed`، `llm.vision` و `llm.transcribe` از چند Provider (ابری OpenAI-compatible، Ollama محلی، دیگران) با حساب توکن/هزینه به ازای زنجیره Principal | نگهداری کلید در Context؛ کلید فقط در Keychain است |
| Provider Manager | مالک وضعیت Instanceها به‌صورت Actor | نگهداری Metadata نصب |
| Process Host | اجرا، نظارت، سقف منابع و کشتن درخت Process | تفسیر معنای Capability |
| MCP Adapter | ترجمه MCP به مدل Capability و برعکس | ساخت پروتکل دوم |
| Scheduler | بیدار کردن Triggerهای زمانی با سیاست مشخص | اجرای مستقیم Capability |
| Event Bus | توزیع داخلی Event با سیاست تحویل هر اشتراک | Transport بین ماشین‌ها |
| Workflow Runner | اجرای گام‌های قطعی با ژورنال گام | تصمیم‌گیری مدل‌محور |
| Store | SQLite و Blob با Migration نسخه‌دار | منطق دامنه |

Agent اصلی کامپوننت Core نیست و Agent داخلیِ پیش‌فرضی وجود ندارد: کاربر چند Agent ثبت می‌کند و یکی را Agent اصلی تعیین می‌کند (صفر یا یک `main_agent_id`). Agentها Provider قابلیت `agent.run`‌اند؛ یا از پروتکل بومی (Process خارجی، Sandboxشده مثل Tool) یا از Agent Loop داخلی اجرا می‌شوند. امتیاز Agent اصلی Grant محدود است، نه دور زدن Policy: درخواست کاربر را پیش‌فرض می‌گیرد و واگذاری می‌کند، اما نمی‌تواند Policy را عوض کند، خودش یا دیگری را Agent اصلی کند، Workflow ثبت کند (فقط پیش‌نویس برای تأیید کاربر) یا اقدام خودش را تأیید کند. بدون Agent اصلی، Runtime قطعی کامل کار می‌کند؛ با Agent اصلیِ ازدسترس‌خارج، درخواست کاربر صف یا خطای ساخت‌یافته می‌گیرد و Scheduleها و Workflowها بی‌اثر می‌مانند؛ Fallback فقط با تعیین کاربر است.

## ۳. ساختار Crateها

شروع با چهار Crate است و SDK از روز اول وجود دارد، چون تنها مسیر مجاز Tool خارجی است:

| Crate | محتوا | وابستگی مجاز |
|---|---|---|
| `veytron-core` | دامنه خالص sync: Capability، Descriptor، Manifest Agent، زنجیره Principal و قواعد واگذاری، Lifecycle، خطاها | هیچ Crate داخلی |
| `veytron-runtime` | Executor، Policy، Registry، Agent Registry، Agent Loop داخلی، Providerهای `llm.*`، Hostها، MCP، Store، Scheduler | فقط `veytron-core` |
| `veytron-sdk` | قرارداد عمومی توسعه Tool بومی و Manifest Agent | فقط `veytron-core` و پروتکل عمومی |
| `veytron-cli` | کتابخانه و باینری Daemon و CLI | Crateهای بالا |

قواعد:

- `veytron-core` هیچ IO و async ندارد و به Tokio وابسته نیست.
- Tool خارجی فقط پروتکل عمومی و `veytron-sdk` را می‌شناسد، نه Crate داخلی.
- قواعد Dependency بین Crateها در کامپایل enforce می‌شوند و مرز ماژول‌های داخل Runtime با تست معماری خودکار در CI بررسی می‌شود، نه فقط Review.
- UI فقط Runtime API را مصرف می‌کند، حتی اگر هم‌زبان باشد.
- شکستن `veytron-runtime` به Crateهای جدا نیازمند اثبات مرز و ADR است؛
  تفکیک بیشتر با معیار دو از سه و استثنای Crate عمومی انجام می‌شود.

## ۴. مالکیت وضعیت

| وضعیت | مالک | خواننده‌ها |
|---|---|---|
| Descriptor نصب‌شده | Registry در SQLite | Snapshot نسخه‌دار در حافظه |
| وضعیت Instance | Provider Manager Actor | پیام و Snapshot خواندنی |
| Policy کاربر | Store با کش نسخه‌دار در حافظه | Executor؛ تغییر Policy نسخه را بالا می‌برد و Invocation در جریان با نسخه شروع خودش تمام می‌شود |
| ژورنال اجرا و Event | Store، فقط Append | CLI و Workflow Runner |
| Offset اشتراک پایدار | Store | Event Bus هنگام Restart |
| Secret | Keychain سیستم‌عامل با نام شامل `tool_id` | فقط Process مقصد از IPC یا FD؛ برای Long-lived تا Restart معتبر و ابطال یعنی Restart |
| Agentهای ثبت‌شده و `main_agent_id` | Agent Registry در SQLite | Snapshot نسخه‌دار؛ نوشتن تعیین فقط از مسیر کاربر + OS re-auth و با Audit |
| بودجه و زیربودجه واگذاری | Delegation Guard با دفتر ثبت در Store | Executor؛ رزرو اتمیک پیش از واگذاری و تسویه با هزینه واقعی `llm.*`/گام‌ها |
| کلید Provider مدل | Keychain سیستم‌عامل | فقط Provider مدل مقصد؛ هرگز در Context مدل یا Agent |

هیچ وضعیتی دو مالک ندارد. خواننده‌ای که به وضعیت تازه نیاز دارد نسخه Snapshot
را بررسی می‌کند و در صورت کهنگی، تازه‌سازی می‌خواهد؛ وضعیت پاره هرگز دیده نمی‌شود.

## ۵. قراردادهای داخلی کلیدی

- **Executor به Policy:** پرسش تصمیم با Capability، Principal، Trigger و Side Effect؛
  پاسخ allow، ask یا deny با دلیل ثبت‌شدنی.
- **Resolver به Registry:** خواندن Snapshot با نسخه؛ خروجی Provider انتخاب‌شده
  به‌همراه ورودی‌های امتیاز برای ژورنال.
- **Provider Manager به Host:** دستور Start، Stop، Restart و Health Check؛
  رویداد تغییر وضعیت در جهت عکس.
- **Agent Registry به Executor:** Snapshot Agentها و `main_agent_id` جاری؛ نبود Agent اصلی وضعیت معتبر است و مسیر قطعی را نمی‌بندد.
- **Executor به Delegation Guard:** درخواست واگذاری با زنجیره Principal و بودجه باقی‌مانده؛ پاسخ زیربودجه بریده‌شده یا رد ساخت‌یافته (عمق بیش از ۳، چرخه، سقف موازی، بودجه ناکافی).
- **Resolver برای `llm.*`:** Traitهای اعلام‌شده Providerها و قید Local-only احتمالی ورودی‌اند؛ Provider انتخاب‌شده و دلیل مسیریابی در ژورنال ثبت می‌شود تا انتخاب بازتولیدپذیر باشد.
- **Event Bus به اشتراک پایدار:** تحویل حداقل یک‌بار با `event_ack` پس از Commit و Offset به ازای مشترک و موضوع و ناشر؛ مصرف‌کننده کند صف پایدار روی دیسک دارد و پس از سقف تلاش Dead-Letter می‌شود، بدون Backpressure به ناشر.

## ۶. Built-in و مرز آن

In-Process فقط برای فهرست مجاز Built-in است:

| مجاز | ممنوع |
|---|---|
| تبدیل داده قطعی و بدون IO | دسترسی شبکه و فایل دلخواه |
| ابزار محاسباتی کوچک و خالص | مدل سنگین و پردازش طولانی |
|  | کد شخص ثالث، به هر شکل |

Scheduler و Policy کامپوننت Runtime‌اند، نه Built-in Tool، و از این فهرست بیرون‌اند. Agent Loop داخلی هم کامپوننت Runtime است، نه Tool: خودش IO مستقیم ندارد و هر فراخوانی مدل یا Tool را فقط از مسیر Executor و Policy انجام می‌دهد؛ Agent خارجی برعکس، Process جدا و Sandboxشده مثل Tool است و کد شخص ثالث هرگز In-Process نمی‌شود. Activity Tracker هم Out-of-Process است چون به API سیستم‌عامل و داده حساس دسترسی دارد. معیار ورود به فهرست: بدون IO، قطعی، کوچک و قابل تست کامل. هر Built-in جدید ADR می‌خواهد؛ همه‌چیز دیگر Out-of-Process یا MCP است.

## ۷. خطا و شکست کامپوننت

| شکست | رفتار |
|---|---|
| Provider کرش می‌کند | Instance به Failed، Invocation با خطای ساخت‌یافته، Restart با Backoff |
| Store در دسترس نیست | اجرا متوقف می‌شود؛ اجرای بدون ژورنال ممنوع است |
| Catalog کهنه است | نسخه Snapshot گزارش و تازه‌سازی انجام می‌شود؛ Capability انتخاب‌شده‌ای که دیگر در Registry نیست خطای صریح می‌دهد |
| Policy در ۲۵۰ میلی‌ثانیه پاسخ نمی‌دهد | پیش‌فرض deny؛ سکوت هرگز allow نیست |
| Event Bus صف پر دارد | موقت: Drop با Gap صریح؛ پایدار: صف دیسکی و Dead-Letter پس از سقف تلاش |
| Agent اصلی تعیین نشده است | Runtime قطعی کامل؛ فقط مسیر درخواست مدل‌محور وجود ندارد |
| Agent اصلی در دسترس نیست | درخواست کاربر صف محدود یا `agent_unavailable` ساخت‌یافته؛ Schedule و Workflow بی‌اثر؛ Fallback فقط اگر کاربر تعیین کرده باشد |
| واگذاری چرخه‌ای یا عمیق‌تر از ۳ | رد ساخت‌یافته (`delegation_cycle`) پیش از اجرا و ثبت در ژورنال |
| زیربودجه تمام می‌شود | توقف واگذاری و فراخوانی تازه با `budget_exceeded`؛ هزینه انجام‌شده در دفتر بودجه می‌ماند |
| Provider مدل در دسترس نیست | `model_unavailable` ساخت‌یافته؛ مسیریابی دوباره فقط طبق Trait و Policy ثبت‌شده، نه حدس خاموش |

## ۸. معیار پذیرش

- نمودار وابستگی Crateها با `cargo tree` با جدول بخش ۳ منطبق است.
- هیچ کامپوننت‌ای خارج از مسئولیت جدول بخش ۲ کاری انجام نمی‌دهد؛ بازبینی کد این را می‌سنجد.
- کشتن هر Provider در تست، Daemon را زنده و ژورنال را کامل نگه می‌دارد.
- با صفر Agent اصلی، سناریوی قطعی مرجع (Schedule + Workflow + Tool) کامل اجرا می‌شود.
- کشتن Agent اصلی وسط درخواست، Schedule در جریان را متوقف نمی‌کند و درخواست کاربر صف یا خطای ساخت‌یافته می‌گیرد.
- واگذاری سه‌لایه با زیربودجه اجرا و لایه چهارم و چرخه پیش از اجرا رد می‌شوند؛ زنجیره Principal در ژورنال کامل است.

## اسناد مرتبط

- [زمینه سیستم](system-context.md)
- [مدل هم‌زمانی](concurrency-model.md)
- [جریان داده](data-flow.md)
- [واژه‌نامه](../00-overview/glossary.md)
- [تعریف محصول](../00-overview/product-definition.md)
