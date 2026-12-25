# ADR 0003: Policy and Audit

**هدف این سند:** لایه Policy جدا از Capability و Audit اجباری برای اجرای کد روی ماشین کاربر را قفل می‌کند.
**وضعیت:** Baseline v3.2 — 2026-12-25
**Status:** Accepted
**Date:** 2026-12-24
**Supersedes:** —
**شرط بازبینی (Review condition):** ورود کاربر یا دستگاه دوم، یا شواهدی که اصطکاک Approval
کاربر را به تأیید کور عادت داده است، این تصمیم را بازبینی می‌کند.

## Context

طرح اولیه Permission و RBAC را حذف کرده بود، ولی Veytron کد دلخواه اجرا می‌کند
و به دوربین، میکروفون و فایل‌سیستم دسترسی دارد. Process Isolation امنیت نیست؛
Tool بیرونی با همان کاربر سیستم‌عامل اجرا می‌شود. Agent هم بر اساس خروجی Tool تصمیم می‌گیرد
و در معرض Prompt Injection است. Policy بدون احراز صدا زننده فقط روی کاغذ است.

## Decision

- Policy لایه‌ای جدا از Capability است: Capability می‌گوید چه کاری ممکن است،
  Policy می‌گوید چه کسی و با چه شرطی می‌تواند انجامش دهد؛
- Principal احرازشده (`user`، `agent`، `workflow-run`، `tool`) از منبع Trigger
  (`manual`، `schedule`، `event`) جداست: Trigger هرگز اختیار نمی‌دهد و فقط در
  Audit ثبت می‌شود. احراز با توکن ۲۵۶ بیتی به ازای هر Session روی IPC و بررسی
  PID همتا انجام می‌شود؛
- پیش‌فرض بر اساس کلاس Side Effect برای همه Principalهای غیرکاربر یکسان است،
  نه فقط Agent: `none` و `read` مجاز، `write` و `external` و `destructive`
  نیازمند Approval یا Grant محدوده‌دار، و صدا زننده ناشناخته `deny`.
  اجرای بدون کاربر حاضر (Schedule یا Event) نمی‌تواند `ask` را پاسخ دهد؛
  بدون Grant محدوده‌دار، رد یا به تعویق می‌افتد؛
- اعتماد به تعریف Workflow: فقط کانال کاربر Workflow را ثبت یا ویرایش می‌کند و
  گام‌های حساس هنگام ثبت، با ورودی و مسیر محدوده‌دار، یک‌بار تأیید می‌شوند؛
  اجرای زمان‌بندی‌شده داخل همان محدوده `allow` است و انحراف از آن `ask` می‌شود.
  تغییر تعریف یعنی تأیید دوباره و احراز مجدد سیستم‌عامل؛
- Approval فقط از TTY تعاملی یا UI گرفته می‌شود، یک‌بارمصرف و مهلت‌دار است و به
  `hash(capability, provider, input, grant_version, policy_version)` گره خورده؛
  Retry روی Provider دیگر یا با ورودی دیگر تأیید تازه می‌خواهد. جهش از CLI
  غیرتعاملی (بدون TTY) رد می‌شود؛
- Audit اجباری و Tamper-Evident است، نه «غیرقابل ویرایش»: زنجیره Hash به‌همراه
  Checkpoint امضاشده که Anchor آن در Keychain سیستم‌عامل نگه داشته می‌شود، تا
  بازنویسی یا بریدن انتهای زنجیره آشکار شود. هر تصمیم Policy و اجرای حساس ثبت می‌شود؛
- Secret فقط در Keychain سیستم‌عامل است و از مسیر IPC احرازشده یا File Descriptor
  به Process هدف می‌رسد، نه Environment؛ Environment فقط مسیر Legacy برای
  Serverهایی است که راه دیگری ندارند، با خطر صریح خوانده شدن از `/proc` و ارث
  رسیدن به فرزندان، فعال‌سازی به ازای هر Provider و ثبت در Audit.
  Secret هرگز در Manifest، Config یا لاگ نمی‌آید؛
- هر Tool، Path Grant و Network Grant مشخص دارد؛ Package Tool با minisign امضا
  و Hash آن Pin می‌شود و در نصب و بارگذاری بررسی می‌شود؛
- محتوای Tool و Event و حافظه داده است، هرگز دستور نیست؛ هیچ Principalای
  نمی‌تواند Policy خودش را بالا ببرد و تلاشش Audit می‌شود؛
- **به‌روزرسانی v3.2 — Delegation Grant و Principal Chain (ADR 0011):**
  Agent اصلی تعیین‌شده توسط کاربر Principal ویژه نیست؛ اختیارش Grant
  محدوده‌دار است و هر فراخوانی‌اش از همان Policy می‌گذرد. هنگام Delegation
  به Sub-Agent، یک Delegation Grant صادر می‌شود که Sub-Budget بریده‌شده از
  Budget والد (Token، هزینه، گام، زمان)، عمق باقی‌مانده (سقف کل ۳)، سقف
  Delegation موازی و مجموعه Capability مجاز را حمل می‌کند؛ Policy فرزند
  اشتراک Policy والد و Manifest خودش است و هرگز از والد شل‌تر نمی‌شود و
  چرخه Delegation پیش از شروع اجرا رد می‌شود. Principal Chain کامل
  (`user -> main -> sub -> tool`) با Correlation ID در ژورنال و Audit ثبت
  می‌شود و تصمیم Policy روی همان زنجیره اعمال و منتسب می‌شود، نه فقط روی
  آخرین صدا زننده؛
- تعیین، جایگزینی و حذف Agent اصلی و Fallback فقط از کانال تعاملی کاربر و با
  Re-auth سیستم‌عامل ممکن است و در Audit ثبت می‌شود؛ هیچ Agentای نمی‌تواند
  خودش یا دیگری را Agent اصلی کند، Policy را تغییر دهد، Workflow ثبت کند
  (فقط پیش‌نویس برای تأیید کاربر) یا عمل خودش را Approve کند و تلاش برای
  هرکدام رد و Audit می‌شود. خروجی Sub-Agent برای Agent اصلی داده است، نه
  دستور، و Prompt Injection از این مسیر Approval را دور نمی‌زند؛
- فراخوانی `llm.*` هم Capability است و از Policy می‌گذرد: Local-only
  Pinning یک قید Policy است و نقض آن با Fallback به Provider ابری مجاز
  نیست؛ کلید Model Provider Secret است و قواعد Secret بالا درباره‌اش کامل
  اعمال می‌شود و هرگز وارد Context مدل نمی‌شود.

## Consequences

- این RBAC سازمانی نیست؛ حداقل ایمنی اجرای کد روی ماشین کاربر است؛
- ریسک باقیمانده صادقانه ثبت می‌شود: Process هم‌کاربرِ آلوده هنوز می‌تواند به
  فایل توکن یا TTY کاربر حمله کند؛ این مدل آن را حذف نمی‌کند، فقط سطحش را کم می‌کند؛
- اصطکاک Approval واقعی است و با Grant محدوده‌دار و حافظه تصمیم کاربر کم می‌شود،
  نه با حذف Policy؛ هر مسیر اجرا، از جمله Schedule و Workflow، از Policy می‌گذرد؛
- شعاع انفجار Agent اصلی با Delegation Grant، اشتراک Policy، Sub-Budget و
  سقف عمق محدود می‌شود، ولی Agent اصلی همچنان پراختیارترین Principal غیرکاربر
  است؛ Audit مربوط به Principal Chain شرط لازم پاسخ‌گویی است و حذف یا نمونه‌برداری
  از آن برای صرفه‌جویی ممنوع است.

## اسناد مرتبط

- [Policy، Approval و Audit](../03-runtime/policy-approval-audit.md)
- [ADR 0002: لایه اجرای MCP](0002-mcp-native-execution-layer.md)
- [ADR 0010: Remote به تعویق افتاده](0010-remote-deferred-threat-model.md)
- [ADR 0011: Agent اصلی تعیین‌شده توسط کاربر و مدل‌ها به‌عنوان Capability](0011-main-agent-and-model-capabilities.md)
