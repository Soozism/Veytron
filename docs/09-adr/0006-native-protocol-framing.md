# ADR 0006: Native Protocol Framing

**هدف این سند:** Framing، سقف پیام و قواعد نسخه‌بندی پروتکل بومی Toolهای Long-lived را قفل می‌کند.
**وضعیت:** Baseline v3.2 — 2026-12-25
**Status:** Accepted
**Date:** 2026-12-24
**Supersedes:** —
**شرط بازبینی (Review condition):** نیاز اندازه‌گیری‌شده به Transport دوم یا داده باینری
پرسرعت که Blob Handle پاسخ‌گویش نباشد، این تصمیم را بازبینی می‌کند.

## Context

پروتکل بومی فقط برای Toolهای Long-lived و Event-producing لازم است، چون Toolهای
Invocation-oriented از MCP می‌آیند. Framing بین Length-Delimited و JSON Lines باز بود
و سقف اندازه پیام، داده باینری، Backpressure و انتشار لغو تعریف نشده بود.
Frame شانزده مگابایتی بدون احراز همتا و پیش از تخصیص حافظه، سطح DoS می‌سازد.

## Decision

- یک پروتکل بومی وجود دارد: JSON با Framing طول‌دار؛
  چهار بایت Big-Endian طول، سپس بدنه JSON. طول پیش از تخصیص حافظه بررسی می‌شود؛
- Handshake اول احراز است: توکن ۲۵۶ بیتی به ازای هر نمونه Tool به‌همراه بررسی
  PID همتا؛ پیش از احراز هیچ پیام دیگری پذیرفته نمی‌شود. در Handshake نسخه
  Protocol و قابلیت‌ها (Capability Negotiation) مذاکره می‌شوند؛ قابلیت ناشناخته
  اختیاری نادیده گرفته و قابلیت اجباری پشتیبانی‌نشده با خطای صریح رد می‌شود؛
- سقف Frame کنترلی و داده جداست: پیام کنترلی (Handshake، لغو، Credit، ACK)
  حداکثر ۶۴ KiB و Frame داده حداکثر ۱۶ MiB؛ داده بزرگ‌تر با Blob Handle جابه‌جا می‌شود؛
- هر پیام `message_id` دارد؛ پاسخ `in_reply_to` پیام درخواست را حمل می‌کند و
  Frameهای Stream یک `stream_id` مشترک دارند. شناسه درخواست در هر جهت اتصال
  یکتاست و استفاده دوباره از شناسه در حال انجام خطاست؛
- نوع پیام ناشناخته با Frame معتبر، خطای صریح برمی‌گرداند و اتصال باز می‌ماند؛
  طول نامعتبر (بیش از سقف) یا JSON نامعتبر یعنی بستن فوری اتصال، بدون تلاش
  برای پاسخ روی Framing خراب؛
- Stream با Credit بایتی کار می‌کند، نه قطعه‌ای: پنجره پیش‌فرض هر Stream یک
  MiB است و تولیدکننده بدون Credit داده نمی‌فرستد. سقف حافظه کل به ازای هر
  اتصال و سقف سراسری Daemon هر دو اعمال می‌شوند تا Streamهای موازی بودجه را نشکنند؛
- هر درخواست `timeout_ms` نسبی دارد و لغو تا Tool منتشر می‌شود؛ نمایش Deadline
  مطلق فقط برای کاربر و از روی همان مقدار نسبی محاسبه می‌شود؛
- Eventها `publisher_epoch` و شماره ترتیبی پایدار دارند تا پس از Restart
  شناسه رویداد تکراری تولید نشود (ADR 0004)؛
- IPC محلی روی Unix Socket و Windows Named Pipe با ACL کاربر جاری است؛
  Event Bus فقط داخلی است و NATS به تعویق افتاده و هرگز هویت معماری نیست؛
- **یادداشت v3.2 (ADR 0011):** Agent خارجی Provider مربوط به `agent.run`
  روی همین پروتکل بومی است و Framing، احراز، سقف پیام و لغو جداگانه ندارد؛
  Task و ارجاع Context از همین Envelope می‌رود و Secret و کلید مدل هرگز در
  آن نیست. درخواست Capability از طرف Agent خارجی به Runtime برمی‌گردد و از
  Policy و Delegation Grant همان اجرا می‌گذرد، نه از کانال مستقیم به Tool.

## Consequences

- Framing طول‌دار مرز پیام قطعی می‌دهد و برخلاف JSON Lines به Escape حساس نیست؛
- Fixture طلایی Framing در مخزن نگه داشته می‌شود و تغییر آن نیازمند ADR است؛
- Tool بومی در هر زبانی با همین قرارداد ساده قابل نوشتن است و SDK آن را پیاده می‌کند؛
- سقف‌های جدا و Credit بایتی پیچیدگی پروتکل را بالا می‌برند، ولی بدترین حالت
  حافظه از پیش معلوم و داخل بودجه RSS است.

## جزئیات اجرایی

- پیام‌ها Request، Response، Event و Control هستند و هر چهار Envelope مشترک دارند؛
- بستن اتصال با پیام Shutdown و مهلت Drain انجام می‌شود، نه قطع ناگهانی؛
  قطع ناگهانی فقط برای نقض Framing یا احراز است.

## اسناد مرتبط

- [پروتکل بومی](../04-integration/native-protocol.md)
- [ADR 0002: لایه اجرای MCP](0002-mcp-native-execution-layer.md)
- [ADR 0004: معناشناسی تحویل Event](0004-event-delivery-semantics.md)
- [ADR 0011: Agent اصلی تعیین‌شده توسط کاربر و مدل‌ها به‌عنوان Capability](0011-main-agent-and-model-capabilities.md)
