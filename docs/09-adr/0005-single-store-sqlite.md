# ADR 0005: Single Store — SQLite

**هدف این سند:** شروع با یک Store واحد و به تعویق انداختن DuckDB و Knowledge Graph را قفل می‌کند.
**وضعیت:** Baseline v3.2 — 2026-12-25
**Status:** Accepted
**Date:** 2026-12-24
**Supersedes:** —
**شرط بازبینی (Review condition):** نیاز اندازه‌گیری‌شده به تحلیل سنگین روی داده تاریخی
یا چندنویسندگی واقعی، ورود Store دوم را با ADR جدید مطرح می‌کند.

## Context

طرح اولیه از روز اول چهار Store داشت: SQLite، DuckDB، Filesystem و Knowledge Store.
یعنی چهار مسئله Migration، Backup، رمزنگاری و سازگاری بین Storeها، قبل از اینکه
داده واقعی و نیاز اندازه‌گیری‌شده‌ای وجود داشته باشد. DuckDB باندل C++ هم حجم
باینری و زمان کامپایل را بالا می‌برد. از طرف دیگر `synchronous = NORMAL` برای
Audit و Offset یعنی قطع برق می‌تواند آخرین Commitها را از دست بدهد.

## Decision

- تنها Store شروع SQLite با `rusqlite` و حالت WAL است؛
- داده حجیم Blob در فایل با Content Hash نگه داشته می‌شود و ارجاع آن در SQLite است؛
- Registry، ژورنال اجرا، Audit، Offset رویداد و حافظه همه در همان SQLite هستند؛
- دوام دو سطح دارد و صریح است: Transactionهایی که Audit، Offset رویداد یا
  Intent ژورنال اجرا را می‌نویسند با `synchronous = FULL` Commit می‌شوند؛
  بقیه نوشتن‌ها `synchronous = NORMAL` هستند و از دست رفتن آخرین Commit آن‌ها
  در قطع برق پذیرفته شده و در سند Storage اعلام می‌شود؛
- یک Writer Actor مالک اتصال نوشتن است و خواننده‌ها اتصال جدا دارند؛
  `foreign_keys` و `busy_timeout` روی هر اتصال تنظیم می‌شوند؛
- Migration نسخه‌دار است، روی دیتابیس موجود Drift‌کرده هم آزموده می‌شود
  و اجرای دوباره آن بی‌اثر است؛
- Backup با SQLite Backup API به‌همراه Manifest گرفته می‌شود: Blobهای ارجاع‌شده
  در طول Backup Pin می‌شوند تا GC آن‌ها را حذف نکند، خروجی اول در مسیر Staging
  نوشته و `fsync` می‌شود و بعد با Rename اتمیک سر جایش می‌نشیند؛
- Restore در دایرکتوری Staging انجام می‌شود، فایل‌های WAL و SHM موجود قرنطینه
  می‌شوند (حذف نمی‌شوند) و پیش از فعال‌سازی، Integrity Check دیتابیس و بررسی
  ارجاع Blobها (وجود فایل و تطابق Hash هر ارجاع) باید پاس شود؛
- ژورنال اجرا داخل Backup هست و این آگاهانه پذیرفته می‌شود، چون Backup API کل
  دیتابیس را کپی می‌کند و حذف انتخابی از آن ممکن نیست؛ خروجی انتخابی سند جداگانه‌ای است؛
- رمزنگاری در حالت استراحت بر عهده رمزنگاری دیسک سیستم‌عامل است و SQLCipher
  گزینه بعدی با ADR جداگانه است؛ DuckDB و Knowledge Graph فقط با نیاز
  اندازه‌گیری‌شده و ADR جدید وارد می‌شوند؛
- هر واقعیت حافظه Provenance دارد و واقعیت مدل‌ساخته تا تأیید یا تأیید متقابل در قرنطینه است؛
- **یادداشت v3.2 (ADR 0011):** Agent Registry در همان SQLite است: جدول
  `agents` برای Manifest هر Agent ثبت‌شده (شناسه، نام نمایشی، Model Binding،
  ارجاع System Prompt، Capabilityهای مجاز، سقف Budget و حقوق Delegation) و
  تعیین Agent اصلی و Fallback به‌صورت `main_agent_id` و `fallback_agent_id`
  در پیکربندی Singleton، با قید صفر یا یک Agent اصلی. تغییر تعیین Agent اصلی
  و رکورد Audit آن در یک Transaction نوشته می‌شوند. حساب Token و هزینه از
  ژورنال اجرا و Principal Chain مشتق می‌شود و جدول شمارنده جدا ندارد. کلید
  Model Provider در دیتابیس نیست؛ فقط ارجاع Keychain نگه داشته می‌شود و
  Backup و Export آن را حمل نمی‌کنند. افزودن این جدول‌ها Migration از نوع
  Expand است تا Rollback داخل پنجره، تعیین Agent اصلی را حذف نکند.

## Consequences

- یک مسئله Backup و Migration و سازگاری وجود دارد، نه چهار تا؛
- `synchronous = FULL` روی مسیر Audit و ژورنال هزینه تأخیر دارد؛ این هزینه
  اندازه‌گیری و در بودجه عملکرد حساب می‌شود، نه اینکه با NORMAL پنهان شود؛
- تحلیل سنگین روی داده تاریخی در MVP محدود است و این محدودیت آگاهانه پذیرفته می‌شود؛
- مرز Store پشت Trait است تا افزودن Store دوم بعداً بازطراحی نخواهد.

## جزئیات اجرایی

- هر جدول کاربری کلید اصلی پایدار و ستون‌های `owner_id` و `device_id` دارد؛
  استثناها فقط جداول سیستمی‌اند (`schema_migrations`، Meta داخلی و ایندکس Blob
  محتوامحور) و فهرستشان در سند Storage بسته است؛ جدول جدید یا این دو ستون را
  دارد یا استثنایش آنجا ثبت می‌شود؛
- ایندکس فقط با پرس‌وجوی واقعی و اندازه‌گیری ساخته می‌شود؛
- صحت دیتابیس در شروع Daemon بررسی و خرابی آن با خطای صریح گزارش می‌شود.

## اسناد مرتبط

- [Storage](../05-data/storage.md)
- [Backup و Migration](../05-data/backup-and-migration.md)
- [ADR 0004: معناشناسی تحویل Event](0004-event-delivery-semantics.md)
- [ADR 0011: Agent اصلی تعیین‌شده توسط کاربر و مدل‌ها به‌عنوان Capability](0011-main-agent-and-model-capabilities.md)
