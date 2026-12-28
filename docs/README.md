# Veytron — مجموعه مستندات پروژه

**هدف این سند:** نقشه راه کل مستندات؛ هر دایرکتوری و فایل موضوع مشخص خودش را دارد و از اینجا پیدا می‌شود.
**وضعیت:** Baseline v3.2 — 2026-12-25

Veytron یک Runtime شخصی Local-First و LLM-Optional است که در آن Agent اصلیِ تعیین‌شده توسط کاربر، Agentها و مدل‌ها و Toolها را زیر Policy و Audit هماهنگ می‌کند؛ اجرای قطعی بدون هیچ Agentای همچنان باقی است.
MCP ابزارها را قابل صدا زدن می‌کند و Veytron آن‌ها را بدون نیاز به Agent قابل اجرا، زمان‌بندی و ترکیب می‌کند.
هیچ Agent مرکزیِ داخلی (Built-in Core Agent) وجود ندارد: کاربر چند Agent ثبت یا معرفی می‌کند و حداکثر یکی از آن‌ها را Agent اصلی تعیین می‌کند؛ Agentهای ثبت‌شده Providerهای Capability به نام `agent.run` و مدل‌ها Capabilityهای فضای نام `llm.*` هستند.
Principal احرازشده (User، Agent اصلی، Sub-agent، Workflow-run یا Tool) از Trigger source (Manual، Schedule یا Event) جداست؛ همه از یک مسیر اجرا عبور می‌کنند و Policy روی Principal اعمال می‌شود، نه روی ادعای صدا زننده.

این مجموعه نسخه اصلاح‌شده سند یکپارچه قبلی است؛ برای هر ۲۰ ایراد گزارش بررسی معماری اصلاح طراحی ثبت شده و در Baseline v3.1 ایرادهای بازبینی فنی همان مجموعه نیز اصلاح شده‌اند. همه اصلاح‌های امنیت و دوام v3.1 در v3.2 حفظ شده‌اند.

### خلاصه تغییر Baseline v3.2 — 2026-12-25

- Agent مرکزی داخلی حذف شد: Agent موجودیت ثبت‌شده با Manifest است و کاربر صفر یا یک Agent اصلی (`main_agent_id`) فقط از کانال تعاملی و با احراز مجدد سیستم‌عامل تعیین می‌کند؛ تعیین و تغییر آن Audit می‌شود.
- Agent اصلی سایر Agentها (Providerهای `agent.run`) و Toolها و مدل‌ها را هماهنگ و با Sub-budget واگذار می‌کند؛ امتیازهایش Grant محدود است، نه دور زدن Policy: نمی‌تواند Policy را تغییر دهد، خودش یا دیگری را Agent اصلی کند، Workflow ثبت کند (فقط پیش‌نویس برای تأیید کاربر پیشنهاد می‌دهد) یا عمل خودش را تأیید کند.
- مدل‌ها Capabilityهای `llm.*` با چند Provider و Routing قطعی و ثبت‌شده‌اند، نه Principal و نه مرکز سیستم.
- نبودن Agent اصلی یعنی Runtime قطعی همچنان کامل کار می‌کند؛ از دسترس خارج شدن Agent اصلی درخواست‌های کاربر را صف یا با خطای ساخت‌یافته متوقف می‌کند و Schedule و Workflowها را مختل نمی‌کند.
- MVP به Agent Registry و تعیین Agent اصلی و یک Agent Loop داخلی و `llm.chat` با دو Provider و واگذاری به یک Sub-agent گسترش یافت؛ اثر صادقانه بر برنامه: **+۲ هفته** (از ۱۲ به ۱۴ هفته پاره‌وقت)، مگر با معامله دامنه صریح.
- تصمیم این تغییر در ADR 0011 ثبت می‌شود که در `09-adr/` قرار خواهد گرفت (ویرایشگر دیگری آن را اضافه می‌کند)؛ تا افزوده شدن آن، این خلاصه و اسناد به‌روزشده مرجع جاری‌اند.
سندهای قبلی و گزارش‌های بررسی در `docs/archive/` در ریشه Repository نگه داشته می‌شوند؛ آن پوشه جزو این مجموعه نیست و مرجع جاری محسوب نمی‌شود.
هر Baseline با Changelog همراه است: تغییر تصمیم، سند متأثر و دلیل آن در همان انتشار ثبت می‌شود.
اسناد عمومی پروژه (README و CONTRIBUTING و Issue) انگلیسی خواهند بود؛ این مجموعه مرجع داخلی فارسی است.

## ترتیب خواندن

1. تازه‌وارد: `00-overview/` سپس `07-product/mvp-vertical-slice.md`
2. پیاده‌ساز Core: `01-architecture/` و `02-domain/` و `03-runtime/`
3. توسعه‌دهنده Tool: `02-domain/capability-contract.md` و `04-integration/`
4. بازبین امنیت: اول `02-domain/capability-contract.md`، بعد `06-security/` و `03-runtime/policy-approval-audit.md`
5. تصمیم‌ها: `09-adr/` — هر تصمیم کلیدی یک سند جدا با دلیل و پیامد

## نقشه دایرکتوری‌ها

### 00-overview — کلیات محصول
- [vision.md](00-overview/vision.md) — چشم‌انداز و مسئله‌ای که Veytron حل می‌کند
- [product-definition.md](00-overview/product-definition.md) — تعریف محصول، کاربر و ارزش پیشنهادی
- [glossary.md](00-overview/glossary.md) — واژه‌نامه رسمی مفاهیم
- [principles-and-invariants.md](00-overview/principles-and-invariants.md) — اصول و Invariantهای غیرقابل نقض
- [scope-and-non-goals.md](00-overview/scope-and-non-goals.md) — دامنه و چیزهایی که عمداً ساخته نمی‌شوند

### 01-architecture — معماری کلان
- [system-context.md](01-architecture/system-context.md) — مرز سیستم و بازیگران بیرونی
- [component-model.md](01-architecture/component-model.md) — کامپوننت‌ها و مسئولیت هر کدام
- [concurrency-model.md](01-architecture/concurrency-model.md) — مدل هم‌زمانی Tokio، Actor و RwLock
- [data-flow.md](01-architecture/data-flow.md) — جریان داده در سناریوهای اصلی
- [deployment-topology.md](01-architecture/deployment-topology.md) — توپولوژی استقرار روی دستگاه کاربر

### 02-domain — مدل دامنه و قراردادها
- [capability-contract.md](02-domain/capability-contract.md) — قرارداد Capability: Schema، اثر جانبی، Idempotency، نسخه
- [tool-provider-manifest.md](02-domain/tool-provider-manifest.md) — مدل Tool و Provider و Manifest
- [registry-catalog-resolver.md](02-domain/registry-catalog-resolver.md) — Registry مرجع حقیقت، Catalog مدل خواندنی، Resolver قطعی
- [lifecycle-and-health.md](02-domain/lifecycle-and-health.md) — چرخه عمر و سلامت، جدا از Invocation

### 03-runtime — رفتار زمان اجرا
- [execution-engine.md](03-runtime/execution-engine.md) — مسیر واحد اجرا، Timeout و Cancellation
- [policy-approval-audit.md](03-runtime/policy-approval-audit.md) — Policy جدا از Capability، Approval و Audit زنجیره‌ای
- [scheduler.md](03-runtime/scheduler.md) — زمان‌بندی با منطقه زمانی، DST و اجرای از دست‌رفته
- [events.md](03-runtime/events.md) — معناشناسی تحویل Event و اشتراک پایدار
- [workflow.md](03-runtime/workflow.md) — Workflow قطعی MVP، ساخت زبان طبیعی Must-Have و معناشناسی پایدار آینده
- [agent.md](03-runtime/agent.md) — Agentهای ثبت‌شده، Agent اصلی تعیین‌شده توسط کاربر، `agent.run` و واگذاری با مرزهای سخت

### 04-integration — یکپارچه‌سازی و توسعه‌پذیری
- [mcp-adapter.md](04-integration/mcp-adapter.md) — نگاشت دقیق MCP به مدل Capability
- [native-protocol.md](04-integration/native-protocol.md) — پروتکل بومی Toolهای Long-lived
- [sdk.md](04-integration/sdk.md) — SDK توسعه‌دهنده Tool
- [process-host.md](04-integration/process-host.md) — میزبانی فرایند، محدودیت منابع، Supervision

### 05-data — داده
- [storage.md](05-data/storage.md) — SQLite تنها Store آغازین و معیار ورود Store جدید
- [knowledge-and-context.md](05-data/knowledge-and-context.md) — Fact با Provenance و قرنطینه واقعیت مدل
- [config-and-secrets.md](05-data/config-and-secrets.md) — تفکیک Config از Secret و Keychain
- [backup-and-migration.md](05-data/backup-and-migration.md) — پشتیبان‌گیری، بازیابی آزموده‌شده و Migration

### 06-security — امنیت
- [threat-model.md](06-security/threat-model.md) — دارایی‌ها، مهاجمان، مرزهای اعتماد
- [sandbox-and-permissions.md](06-security/sandbox-and-permissions.md) — Sandbox و Grant مسیر و شبکه و دستگاه
- [supply-chain.md](06-security/supply-chain.md) — امضای Package، Hash Pinning و ابطال
- [remote-and-devices.md](06-security/remote-and-devices.md) — مدل تهدید Remote پیش از ساخت آن

### 07-product — محصول و تحویل
- [mvp-vertical-slice.md](07-product/mvp-vertical-slice.md) — برش عمودی MVP، برنامه هفته‌به‌هفته و معیار خروج
- [roadmap-and-phases.md](07-product/roadmap-and-phases.md) — مراحل بعد از MVP با دروازه نیاز اندازه‌گیری‌شده
- [ui-and-cli.md](07-product/ui-and-cli.md) — CLI اول، UI دسکتاپ GPUI بعد، رفتار Approval
- [packaging-and-update.md](07-product/packaging-and-update.md) — نصب امضاشده و Update با Rollback از MVP

### 08-engineering — مهندسی
- [repository-and-crates.md](08-engineering/repository-and-crates.md) — شروع با چهار Crate شامل SDK از روز اول و معیار تفکیک
- [testing-and-quality.md](08-engineering/testing-and-quality.md) — دروازه‌های کیفیت و تست سناریوی واقعی
- [observability-and-performance.md](08-engineering/observability-and-performance.md) — ژورنال اجرا و بودجه‌های عددی عملکرد
- [release-and-open-source.md](08-engineering/release-and-open-source.md) — انتشار و قواعد اوپن‌سورس

### 09-adr — تصمیم‌های معماری
- [README.md](09-adr/README.md) — فهرست ADRها: Rust، MCP، Policy، Event، SQLite، Framing، Built-in، Crateها و SDK، Scheduler، Remote و ADR 0011 (Agent اصلی تعیین‌شده توسط کاربر و مدل‌ها به‌عنوان Capability) که در `09-adr/` قرار خواهد گرفت

### 10-reference — مرجع سریع
- [error-catalog.md](10-reference/error-catalog.md) — کاتالوگ خطای نرمال‌شده و نگاشت خطای MCP
- [state-machines.md](10-reference/state-machines.md) — جدول کامل انتقال‌های وضعیت
- [acceptance-checklist.md](10-reference/acceptance-checklist.md) — چک‌لیست پذیرش MVP

## نگاشت ایرادهای بررسی قبلی به اصلاح‌ها

| ایراد | اصلاح در این مجموعه |
|---|---|
| پلتفرم قبل از محصول | `07-product/mvp-vertical-slice.md` برش عمودی اول (پاره‌وقت؛ در v3.2 با افزودن Agent و مدل، چهارده هفته) |
| Agent مرکزی داخلی فرض شده بود | v3.2: Agent ثبت‌شده و Agent اصلی تعیین‌شده توسط کاربر، مدل‌ها به‌عنوان `llm.*`؛ ADR 0011 در `09-adr/` |
| امنیت ناکافی | `03-runtime/policy-approval-audit.md` و کل `06-security/` |
| نگاشت MCP نامشخص | `04-integration/mcp-adapter.md` جدول نگاشت کامل |
| قرارداد Capability ناکافی | `02-domain/capability-contract.md` اثر جانبی و Idempotency و اعتماد |
| تحویل Event نامشخص | `03-runtime/events.md` معناشناسی دقیق و Offset پایدار |
| Workflow بدون معناشناسی | `03-runtime/workflow.md` کلید Idempotency و جبران و نسخه قفل‌شده |
| چهار Store زودهنگام | `05-data/storage.md` SQLite تنها با معیار ورود Store جدید |
| سه Transport | `04-integration/native-protocol.md` یک پروتکل، NATS موکول |
| Process Host ویندوز | `04-integration/process-host.md` Job Object و ACL و سقف منابع |
| تناقض Built-in | `09-adr/0007` معیار و سقف Built-in، ADR برای هر مورد جدید |
| Scheduler بدون زمان واقعی | `03-runtime/scheduler.md` منطقه زمانی و DST و خواب سیستم |
| تهدید Remote نامشخص | `06-security/remote-and-devices.md` مدل تهدید پیش از ساخت |
| State Machine ناقص | `10-reference/state-machines.md` جدول کامل انتقال‌ها |
| Observability غایب | `08-engineering/observability-and-performance.md` ژورنال و نگهداری |
| بودجه عملکرد غیرعددی | همان سند، بودجه عددی و پروفایل Raspberry Pi 4 |
| Packaging دیرهنگام | `07-product/packaging-and-update.md` از MVP |
| سند فارسی برای پروژه بین‌المللی | `08-engineering/release-and-open-source.md` اسناد عمومی انگلیسی |
| نام بررسی‌نشده | همان سند، چک GitHub و crates.io و دامنه پیش از قفل نام |
| هشت Crate زودهنگام | `08-engineering/repository-and-crates.md` شروع با چهار Crate شامل SDK از روز اول |
| کاربر واحد فرض پنهان | `owner_id` و `device_id` روی رکوردهای دامنه از روز اول؛ استثناها در واژه‌نامه |
| احراز Principal و Approval | توکن Session روی IPC، Approval فقط تعاملی و گره‌خورده به Hash درخواست |
| تضمین‌های مطلق ناممکن | ژورنال intent/outcome و وضعیت `unknown`؛ تضمین فقط برای گام Idempotent |
| Sandbox و Egress | AppContainer و Landlock و Egress Proxy؛ ادعای صادقانه به ازای هر سیستم‌عامل |
