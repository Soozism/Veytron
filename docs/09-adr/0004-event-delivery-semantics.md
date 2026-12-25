# ADR 0004: Event Delivery Semantics

**هدف این سند:** معناشناسی تحویل، ترتیب و سرریز Event و مدل سازگاری Registry و Catalog را قفل می‌کند.
**وضعیت:** Baseline v3.1 — 2026-12-24
**Status:** Accepted
**Date:** 2026-12-24
**Supersedes:** —
**شرط بازبینی (Review condition):** اگر حجم Event از توان صف دیسکی SQLite بگذرد یا
نیاز واقعی به ترتیب سراسری بین Publisherها ثابت شود، این تصمیم بازبینی می‌شود.

## Context

طرح اولیه تحویل Event را تعریف نکرده بود: حداقل یک‌بار یا حداکثر یک‌بار، ترتیب،
رفتار مصرف‌کننده کند و بیداری Workflow منتظر Event نامشخص بود. ترکیب Actor و RwLock
هم خطر دیده شدن حالت ناسازگار بین Registry و Provider Manager و Catalog داشت.
وعده تحویل حداقل یک‌بار بدون پیام ACK و شناسه اجباری رویداد قابل تحقق نیست.

## Decision

- هر Event یک `event_id` اجباری و یکتا دارد (`publisher_epoch` + شماره ترتیبی
  Publisher) که کلید Dedupe مصرف‌کننده است؛ Event بدون `event_id` رد می‌شود؛
- Subscriber بادوام تحویل حداقل یک‌بار می‌گیرد. Offset به ازای هر سه‌تایی
  `(subscriber, topic, publisher)` نگه داشته می‌شود و فقط با پیام `event_ack`
  جلو می‌رود؛ Subscriber موظف است `event_ack` را فقط پس از Commit بادوام
  پردازش خودش بفرستد، نه هنگام دریافت. بعد از Restart بازپخش از همان Offset است؛
- Subscriber گذرا تحویل حداکثر یک‌بار می‌گیرد، صف محدود دارد و حذف قدیمی‌ترین
  رویداد با نشانگر صریح Gap به او اعلام می‌شود، نه خاموش؛
- ترتیب FIFO فقط به ازای هر Publisher تضمین می‌شود و ترتیب سراسری وجود ندارد؛
- هیچ Backpressureای به Publisher برنمی‌گردد: صف Subscriber بادوام روی دیسک است
  و کندی یا خرابی یک Subscriber انتشار یا Subscriberهای دیگر را متوقف نمی‌کند.
  سهمیه دیسک هر Subscriber سقف دارد و پر شدن آن یعنی Dead-Letter و هشدار،
  نه مسدود شدن Publisher؛
- پس از سقف تلاش تحویل، رویداد Dead-Letter می‌شود: Offset به‌صورت صریح از آن
  عبور می‌کند و این عبور با دلیل و تعداد تلاش در ژورنال و Audit ثبت می‌شود تا
  بازپخش دستی ممکن بماند. حذف خاموش رویداد بادوام ممنوع است؛
- اگر Offset از افق نگهداری ژورنال عقب‌تر باشد، خطای صریح `offset_expired`
  برگردانده می‌شود و Subscriber باید Resync کند؛ پرش خاموش روی رویداد گم‌شده ممنوع است؛
- Workflow منتظر Event اول علاقه خود را با `wait_id` و Offset شروع ثبت می‌کند،
  بعد وضعیت را بررسی می‌کند، تا بیداری بین ثبت و بررسی از دست نرود؛
- Registry با ترتیب Write-Through به‌روز می‌شود: اول Commit در SQLite، بعد
  انتشار Snapshot در حافظه با `registry_version` جدید. Snapshot هنگام شروع
  Daemon از SQLite بازسازی می‌شود و `registry_version` در SQLite نگه داشته
  می‌شود تا پس از Crash قابل بازیابی و یکنواخت صعودی بماند؛
- Catalog Read Model مشتق‌شده و Eventually Consistent است و `registry_version`
  حمل می‌کند؛ Provider Manager با الگوی Actor مالک حالت نمونه‌هاست و خواننده
  Snapshot نسخه‌دار می‌بیند، هرگز حالت پاره نمی‌بیند.

## Consequences

- تحویل حداقل یک‌بار یعنی مصرف‌کننده بادوام باید Idempotent باشد یا با
  `event_id` تکراری‌ها را حذف کند؛ Exactly-Once وعده داده نمی‌شود؛
- نبود ترتیب سراسری سادگی و مقیاس می‌دهد، ولی Workflow نباید روی ترتیب بین
  Publisherها حساب کند؛
- Dead-Letter و `offset_expired` وضعیت قابل مشاهده برای کاربرند، نه لاگ خاموش؛
- صف دیسکی یعنی مصرف دیسک با Subscriber مرده رشد می‌کند؛ سهمیه و هشدار این را مهار می‌کند.

## اسناد مرتبط

- [Eventها](../03-runtime/events.md)
- [ADR 0005: تک‌Store با SQLite](0005-single-store-sqlite.md)
- [ADR 0006: Framing پروتکل بومی](0006-native-protocol-framing.md)
