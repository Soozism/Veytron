# ADR 0002: MCP-Native Execution Layer

**هدف این سند:** نسبت Veytron با MCP و نگاشت دقیق مفاهیم MCP به مدل Capability را قفل می‌کند.
**وضعیت:** Baseline v3.2 — 2026-12-25
**Status:** Accepted
**Date:** 2026-12-24
**Supersedes:** —
**شرط بازبینی (Review condition):** پشتیبانی پایدار `rmcp` از نسخه Stateless پروتکل
(`2026-07-28`) یا کنار رفتن Serverهای هدف از نسخه‌های Handshake، بازبینی را لازم می‌کند.

## Context

MCP پروتکل است، نه Runtime: Scheduler، Trigger، Workflow و لایه اجرای مستقل ندارد
و اجرا در آن از مسیر Tool Call یک Client اتفاق می‌افتد. ارزش Veytron دقیقاً همان
لایه اجرای مستقل است: صدا زننده می‌تواند کاربر، Agent یا Workflow باشد و اجرا
بدون Agent هم، با Trigger زمان‌بندی یا Event، از همان مسیر Policy می‌گذرد.
ساختن پروتکل اختصاصی برای Toolهای Invocation-oriented یعنی از دست دادن اکوسیستم MCP.

## Decision

- نسخه‌های پشتیبانی‌شده پین شده‌اند: `2025-11-25` نسخه اصلی و `2025-06-18` برای سازگاری؛
  نسخه دیگر در Handshake یعنی Provider در وضعیت `unavailable`، بدون تلاش خودکار.
  افزودن نسخه جدید نیازمند به‌روزرسانی جدول قابلیت به ازای نسخه (Capability Table)
  در سند آداپتور MCP و تست هر قابلیت در هر نسخه است، نه مذاکره خاموش؛
- نگاشت مفاهیم MCP:

| MCP | در Veytron |
|---|---|
| Tool | Capability از نوع Invocation-oriented |
| Resource | Capability یکتا به ازای هر Resource یا Template، با Allowlist الگوی URI |
| Prompt | قالب Prompt برای Agent، نه Capability |
| Sampling | پیش‌فرض `deny`؛ در صورت فعال‌سازی، فراخوانی `llm.chat` از مسیر Model Gateway (ADR 0011)؛ در MVP بدون Tool و فقط با `includeContext: none` |
| Elicitation | درخواست داده از کاربر؛ هرگز معادل Approval نیست |

- `resource.read` عمومی وجود ندارد: هر Resource شناسه Capability یکتا دارد
  (مثل `mcp.<server_id>.resource.<slug>`) و Policy روی همان شناسه و الگوی URI
  مجاز در Grant اعمال می‌شود؛ URI خارج از Allowlist پیش از ارسال رد می‌شود؛
- Annotationهای MCP (`readOnlyHint` و مانند آن) هرگز ورودی امنیتی نیستند و فقط
  پیشنهاد نمایشی‌اند. پیش‌فرض Provider نامطمئن `destructive + external +
  non_idempotent` است؛ سبک‌تر کردن آن فقط با تأیید صریح کاربر و ثبت در Audit؛
- هر Descriptor یک `descriptor_hash` روی شکل Canonical خود دارد؛ تغییر Hash یعنی
  Grant و Approvalهای قبلی برای آن Capability معتبر نیستند و تأیید دوباره لازم است؛
- Elicitation معادل Approval نیست: حالت Form فقط داده ورودی می‌گیرد و هرگز
  `ask` مربوط به Policy را ارضا نمی‌کند؛ حالت URL برای جریان‌های حساس است و
  Secret هرگز از مسیر Form گرفته نمی‌شود؛
- Sampling در MVP: Tool در Sampling ممنوع، `includeContext` فقط `none` و فعال‌سازی
  نیازمند Policy صریح با سقف Token و هزینه است؛ OAuth و MCP راه دور به بعد از
  MVP موکول‌اند و MVP فقط Stdio است، بدون ذخیره هیچ Token راه دوری؛
- **به‌روزرسانی v3.2 — Sampling از مسیر `llm.*`:** درخواست Sampling یک
  MCP Server مستقیم به هیچ مدلی نمی‌رسد؛ به فراخوانی Capability مربوط به
  `llm.chat` تبدیل می‌شود و مثل هر فراخوانی مدل از Model Gateway، Routing
  قطعی و ثبت‌شده، Policy و حساب Token و هزینه می‌گذرد (ADR 0011). Principal
  این فراخوانی همان MCP Server درخواست‌کننده در Principal Chain است و هزینه‌اش
  از Budget همان زنجیره کم می‌شود، نه از Budget Agent اصلی، مگر اینکه Agent
  اصلی خودش آن Server را صدا زده باشد. Local-only Pinning و سقف هزینه Sampling
  هر دو اعمال می‌شوند و نبود Provider مجاز `model_unavailable` است، نه ارسال
  خاموش به Provider ابری؛ فعال‌سازی Sampling به ازای هر Server Grant صریح
  کاربر می‌خواهد و پیش‌فرض همچنان `deny` است؛
- Prompt مربوط به MCP قالب برای هر Agent ثبت‌شده است، از جمله Agent اصلی، و
  محتوای آن داده نامطمئن است: System Prompt مربوط به Agent را جایگزین نمی‌کند
  و دستور داخل آن Policy را تغییر نمی‌دهد. Agentها، از جمله Agent اصلی،
  Toolهای MCP را از همان Catalog و مسیر Policy صدا می‌زنند و کانال اختصاصی
  به MCP Server ندارند؛
- Cancel فقط همان Invocation را لغو می‌کند و Session یا Process مشترک Long-lived
  را نمی‌کشد؛ خروجی Tool در سه حالت اعتبارسنجی می‌شود: `strict` پیش‌فرض و رد
  خروجی نامعتبر، `lenient` تحویل با پرچم هشدار و Audit، و `off` فقط برای
  Provider تأییدشده با انتخاب صریح کاربر؛
- Blob Handle فقط بومی است و به MCP داده نمی‌شود؛ محتوای Base64 در پیام MCP
  سقف اندازه دارد و بزرگ‌تر از آن رد می‌شود؛
- قرارداد بومی Veytron فقط برای Toolهای Long-lived و Event-producing است
  و آداپتور MCP با `rmcp`، SDK رسمی Rust، ساخته می‌شود.

## Consequences

- اکوسیستم موجود MCP از روز اول قابل استفاده است و MVP به Tool واقعی می‌رسد؛
- آداپتور باید Session، نرمال‌سازی خطا و جدول قابلیت نسخه‌ها را کامل مدیریت کند،
  وگرنه به Runtime دوم داخل Runtime تبدیل می‌شود؛
- پیش‌فرض سخت‌گیرانه Side Effect در شروع اصطکاک Approval می‌سازد؛ این هزینه
  آگاهانه است و با تأیید کاربر به ازای Provider کم می‌شود، نه با اعتماد به Annotation؛
- Sampling از مسیر `llm.*` یعنی یک مسیر حساب هزینه و Policy برای همه مدل‌ها
  وجود دارد و MCP Server نمی‌تواند با Sampling هزینه یا خروج داده‌ای بسازد که
  در ژورنال و Budget دیده نشود؛ در عوض Sampling به پیکربندی Provider مدل توسط
  کاربر وابسته است و بدون آن `deny` یا `model_unavailable` می‌ماند.

## اسناد مرتبط

- [آداپتور MCP](../04-integration/mcp-adapter.md)
- [ADR 0003: Policy و Audit](0003-policy-and-audit.md)
- [ADR 0006: Framing پروتکل بومی](0006-native-protocol-framing.md)
- [ADR 0011: Agent اصلی تعیین‌شده توسط کاربر و مدل‌ها به‌عنوان Capability](0011-main-agent-and-model-capabilities.md)
