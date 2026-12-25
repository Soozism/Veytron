# ADR 0011: User-Designated Main Agent and Models as Capabilities

**هدف این سند:** نبود Agent هسته‌ای داخلی، تعیین Agent اصلی توسط کاربر و مدل‌های هوش مصنوعی به‌عنوان Capability سیستم را قفل می‌کند.
**وضعیت:** Baseline v3.2 — 2026-12-25
**Status:** Accepted
**Date:** 2026-12-25
**Supersedes:** — (هیچ ADRای را Supersede نمی‌کند؛ چارچوب «Agent به‌عنوان صدا زننده اختیاری» در اسناد Baseline را جزئاً بازتعریف می‌کند)
**شرط بازبینی (Review condition):** نیاز واقعی به چند Agent اصلی هم‌زمان، Delegation عمیق‌تر از سقف ۳ با داده استفاده واقعی، یا Model Providerای که در قرارداد `llm.*` نگنجد، این تصمیم را بازبینی می‌کند.

## Context

در Baseline v3.1 Agent فقط یکی از صدا زننده‌های اختیاری Runtime بود و جایگاهش
در محصول روشن نبود: معلوم نبود درخواست کاربر به چه کسی می‌رسد، چه کسی بین
Agentها و Toolها هماهنگی می‌کند و مدل‌های هوش مصنوعی کجای معماری‌اند.
اصلاح کاربر در 2026-12-25 این ابهام را بست: **Agent هسته‌ای داخلی وجود
ندارد.** کاربر چند Agent را خودش ثبت و معرفی می‌کند و یکی از آن‌ها را
Agent اصلی (Main Agent) تعیین می‌کند؛ Agent اصلی بقیه Agentها و Toolها را
هماهنگ می‌کند و مدل‌های متعدد، Tool و Capability سیستم‌اند، نه بخشی از Core.

این تصمیم باید با سه قید قبلی سازگار بماند: اجرای قطعی بدون Agent
(LLM-Optional)، Policy و Audit اجباری برای همه صدا زننده‌ها (ADR 0003) و
لایه اجرای مستقل روی MCP (ADR 0002). Agent اصلی اگر میان‌بُر Policy داشته
باشد، هر سه قید را می‌شکند و به بزرگ‌ترین سطح حمله سیستم تبدیل می‌شود.

## Decision

- **Agent موجودیت ثبت‌شده است، نه کامپوننت Core:** هر Agent یک Manifest دارد
  (شناسه، نام نمایشی، Model Binding، ارجاع System Prompt، مجموعه Capability
  مجاز، سقف Budget و حقوق Delegation) و Provider مربوط به Capability
  `agent.run` است: ورودی Task و ارجاع Context، خروجی Result و Artifact.
  Agent یا با حلقه Agent داخلی (Built-in Agent Loop) روی تعریف ثبت‌شده اجرا
  می‌شود یا Process خارجی است که با پروتکل بومی وصل می‌شود و مثل Tool
  Sandboxed است (ADR 0007). هیچ Agent از پیش تعیین‌شده یا پیش‌فرضی در محصول
  نیست و نصب تازه هیچ Agentای ندارد.
- **Agent اصلی تعیین کاربر است:** `main_agent_id` حداکثر یک Agent را مشخص
  می‌کند (صفر یا یک) و فقط کاربر از کانال تعاملی و با Re-auth سیستم‌عامل
  می‌تواند آن را تعیین، جایگزین یا حذف کند؛ هر تغییر در Audit ثبت می‌شود.
  Fallback اختیاری هم فقط با تعیین کاربر وجود دارد. هیچ Agentای، از جمله
  Agent اصلی فعلی، نمی‌تواند خودش یا دیگری را Agent اصلی کند.
- **نبود Agent اصلی حالت عادی است:** بدون Agent اصلی، Runtime قطعی کامل کار
  می‌کند: CLI، Schedule، Workflow و Event از همان مسیر Policy اجرا می‌شوند و
  LLM-Optional حفظ می‌شود. در دسترس نبودن Agent اصلی تعیین‌شده درخواست‌های
  کاربر را صف می‌کند یا با خطای ساختاریافته `agent_unavailable` برمی‌گرداند
  (انتخاب کاربر) و Schedule و Workflow قطعی را متوقف نمی‌کند؛ Fallback
  تعیین‌شده، اگر باشد، فقط در همین حالت درخواست را می‌گیرد.
- **اختیار Agent اصلی Grant محدوده‌دار است، نه دور زدن Policy:** Agent اصلی
  درخواست‌های کاربر را به‌صورت پیش‌فرض می‌گیرد و Catalog را شامل Agentهای
  دیگر (Providerهای `agent.run`)، Toolها و Capabilityهای مدل می‌بیند، اما هر
  فراخوانی‌اش از همان Executor و Policy می‌گذرد. Agent اصلی نمی‌تواند Policy
  را تغییر دهد، Workflow ثبت کند (فقط پیش‌نویس پیشنهاد می‌دهد و کاربر تأیید
  می‌کند) یا عمل خودش را Approve کند.
- **Delegation با Sub-Budget و سقف سخت است:** Agent اصلی هنگام Delegate کردن
  به Sub-Agent، Sub-Budget (Token، هزینه، گام و زمان) را از Budget خودش
  می‌بُرد؛ مجموع Sub-Budgetها از Budget والد نمی‌گذرد. عمق Delegation حداکثر
  ۳ است، چرخه (مستقیم و غیرمستقیم) با `delegation_cycle` رد می‌شود و
  Delegation موازی سقف دارد. Policy Sub-Agent اشتراک Policy والد و Manifest
  خودش است و هرگز از والد شل‌تر نمی‌شود. اتمام Budget در هر سطح
  `budget_exceeded` است.
- **Principal Chain در ژورنال ثبت می‌شود:** هر اجرا زنجیره کامل صدا زننده را
  با Correlation ID حمل می‌کند، مثلاً `user -> main -> sub -> tool`، تا
  حساب Token و هزینه و مسئولیت هر اثر جانبی به حلقه درست منتسب شود و
  Prompt Injection در خروجی Sub-Agent یا Tool داده بماند، نه دستور.
- **مدل‌ها Capability هستند:** مدل از مسیر Capabilityهای فضای نام `llm.*`
  در دسترس است: `llm.chat`، `llm.embed`، `llm.vision` و `llm.transcribe`.
  Providerهای متعدد (APIهای OpenAI-compatible، Ollama و مدل محلی و دیگران)
  پشت Model Gateway هستند و Routing بر اساس Trait اعلام‌شده هر Provider
  (Context، Modality، هزینه، تأخیر، Locality/Privacy Class) قطعی و ثبت‌شده
  در ژورنال است: ورودی یکسان، انتخاب و دلیل یکسان. هر Agent یا Model Binding
  مشخص دارد یا `llm.*` صدا می‌زند و Routing انتخاب می‌کند.
- **Secret و حریم خصوصی مدل:** کلید Provider فقط در Keychain سیستم‌عامل است،
  هرگز وارد Context مدل، Manifest، Config یا لاگ نمی‌شود و حساب Token و
  هزینه به ازای Principal Chain نگه داشته می‌شود. Local-only Pinning ممکن
  است: Agent یا Capability پین‌شده هرگز به Provider ابری نمی‌رود و نبود
  Provider محلی سالم `model_unavailable` است، نه Fallback خاموش به ابر.
- **MVP این تصمیم را شامل می‌شود:** Agent Registry، تعیین Agent اصلی، یک
  حلقه Agent داخلی، `llm.chat` با دو Provider (یک ابری OpenAI-compatible و
  Ollama محلی) و Delegation Agent اصلی به یک Sub-Agent در سناریوی پذیرش.
  Sampling مربوط به MCP هم از همین مسیر `llm.*` می‌گذرد (ADR 0002).

## Consequences

- جایگاه محصول روشن می‌شود: Runtimeای که در آن Agent اصلی تعیین‌شده توسط
  کاربر، Agentها و مدل‌ها و Toolها را زیر Policy و Audit هماهنگ می‌کند و
  اجرای قطعی بدون هیچ Agentای باقی می‌ماند؛ کاربر مالک انتخاب Agent و مدل
  است و به هیچ مدل یا Provider خاصی قفل نمی‌شود.
- **شعاع انفجار (Blast Radius) Agent اصلی بزرگ‌ترین ریسک این تصمیم است:**
  Agent اصلی درخواست کاربر و Catalog کامل را می‌بیند و Delegate می‌کند، پس
  آلودگی یا Prompt Injection موفق در آن از هر Sub-Agentی پرهزینه‌تر است.
  مهار آن با همان ابزارهای موجود است، نه اعتماد: Grant محدوده‌دار، اشتراک
  Policy فرزند، Sub-Budget و سقف عمق و موازی‌سازی، Approval برای اثر مخرب،
  ناتوانی از تغییر Policy و تعیین Agent اصلی و ثبت Workflow و Approve عمل
  خود، و Audit کامل Principal Chain. این مهارها شعاع را محدود می‌کنند، حذف
  نمی‌کنند و سند ادعای دیگری نمی‌کند.
- LLM-Optional حفظ می‌شود: نبود Agent اصلی یا خرابی آن اجرای قطعی را نمی‌شکند
  و هزینه مدل فقط وقتی پرداخت می‌شود که کاربر Agent و Provider پیکربندی کرده
  باشد؛ در عوض تجربه «دستیار» بدون پیکربندی کاربر وجود ندارد و نصب تازه
  عمداً Agent آماده ندارد.
- هزینه و فرسودگی Budget سطح حمله تازه‌ای است: حلقه Delegation یا Agent
  پرحرف می‌تواند هزینه واقعی بسازد؛ سقف Budget در هر سطح، هشدار پیش از اتمام
  و حساب به ازای Principal Chain این را قابل مشاهده و محدود می‌کند.
- دامنه MVP بزرگ‌تر می‌شود و برنامه صادقانه حدود **دو هفته** به زمان‌بندی
  پاره‌وقت اضافه می‌کند، مگر اینکه در برابرش از دامنه دیگری کم شود و آن
  معامله صریح در نقشه راه ثبت شود؛ پنهان کردن این هزینه در همان برنامه قبلی
  یعنی بریدن از تست یا Policy، که هر دو ممنوع‌اند.

## جزئیات اجرایی

- Agent Registry و `main_agent_id` در همان SQLite هستند (ADR 0005) و تغییر
  تعیین Agent اصلی Transaction و Audit هم‌زمان دارد؛ Secret مدل در دیتابیس
  نیست و فقط ارجاع Keychain نگه داشته می‌شود.
- حلقه Agent داخلی کامپوننت Runtime است، نه Built-in Capability و نه Agent
  هسته‌ای: IO مستقیم ندارد و مدل و Tool و Sub-Agent را فقط از مسیر Executor
  صدا می‌زند (ADR 0007)؛ برای Agent Loop و Model Gateway Crate جدیدی ساخته
  نمی‌شود و هر دو ماژول می‌مانند تا معیار تفکیک برقرار شود.
- خطاهای این حوزه نرمال‌شده‌اند: `agent_unavailable`، `delegation_cycle`،
  `budget_exceeded` و `model_unavailable`؛ هیچ‌کدام با جایگزینی خاموش Agent
  یا مدل دیگر پوشانده نمی‌شوند.

## اسناد مرتبط

- [ADR 0002: لایه اجرای MCP](0002-mcp-native-execution-layer.md)
- [ADR 0003: Policy و Audit](0003-policy-and-audit.md)
- [ADR 0005: تک‌Store با SQLite](0005-single-store-sqlite.md)
- [ADR 0007: In-Process فقط Built-in](0007-in-process-builtin-only.md)
- [مخزن و ساختار Crateها](../08-engineering/repository-and-crates.md)
- [تست و کیفیت](../08-engineering/testing-and-quality.md)
- [مشاهده‌پذیری و عملکرد](../08-engineering/observability-and-performance.md)
