# ADR 0007: In-Process Built-in Only

**هدف این سند:** سیاست In-Process، معیار Built-in شدن و رفع تناقض آن با توسعه‌پذیری را قفل می‌کند.
**وضعیت:** Baseline v3.2 — 2026-12-25
**Status:** Accepted
**Date:** 2026-12-24
**Supersedes:** —
**شرط بازبینی (Review condition):** بلوغ WASM Component Model برای Plugin شخص ثالث،
یا نیازی که هیچ مسیر Out-of-Process پاسخ‌گویش نباشد، این تصمیم را بازبینی می‌کند.

## Context

Rust ABI پایدار ندارد، پس Plugin بومی شخص ثالث ممکن نیست. از طرف دیگر Invariant معماری
می‌گوید افزودن Tool نباید نیازمند تغییر Core باشد، ولی Tool سیستمی Built-in دقیقاً
با تغییر و Build مجدد Core اضافه می‌شود. بدون سقف روشن، Core به‌تدریج God Object می‌شود.
نسخه قبلی Scheduler و Policy را نمونه Built-in آورده بود، در حالی که هر دو ذاتاً
IO دارند و کامپوننت Runtime‌اند، نه Tool.

## Decision

- In-Process فقط برای Built-inهای Allowlist است و Plugin شخص ثالث In-Process وجود ندارد؛
- Scheduler، Policy، Registry و بقیه کامپوننت‌های Runtime، Tool نیستند: در
  Allowlist نمی‌آیند، Capability منتشر نمی‌کنند و از مسیر Policy صدا زده نمی‌شوند؛
  آن‌ها خودِ Runtime‌اند و معیار Built-in درباره‌شان صدق نمی‌کند؛
- Built-in فقط تبدیل داده خالص است. معیار، هر پنج شرط با هم: بدون IO، بدون
  شبکه، بدون فایل‌سیستم، بدون Keychain و Environment، قطعی و کوچک؛ نمونه مجاز:
  تبدیل قالب و واحد، قالب‌بندی متن، Hash و اعتبارسنجی Schema روی داده ورودی؛
- هر چیز دیگر Out-of-Process یا از مسیر MCP اجرا می‌شود؛
- افزودن Built-in جدید نیازمند ADR است و در آن باید دلیل رد مسیر Out-of-Process بیاید؛
- پروفایل Workspace روی `panic = "unwind"` قفل است (ADR 0001)؛ Panic در Built-in
  با `catch_unwind` گرفته و به خطای ساختاریافته تبدیل می‌شود و حالت آن نمونه پس
  از Panic دور انداخته می‌شود. این جایگزین Process Isolation نیست؛
- WASM با Component Model مسیر آینده Plugin شخص ثالث است و تا آن زمان
  هیچ قراردادی نباید فرض کند Plugin بومی وجود دارد؛
- **یادداشت v3.2 (ADR 0011):** Agent خارجی شخص ثالث است و مثل Tool
  Out-of-Process و Sandboxed اجرا می‌شود؛ Provider بودن برای `agent.run`
  هیچ استثنای In-Process نمی‌سازد. حلقه Agent داخلی (Built-in Agent Loop)
  Built-in Capability نیست و به Allowlist اضافه نمی‌شود: کامپوننت Runtime
  است که تعریف Agent ثبت‌شده توسط کاربر را اجرا می‌کند، IO مستقیم ندارد و
  مدل و Tool و Sub-Agent را فقط از مسیر Executor و Policy صدا می‌زند؛
  Panic آن با همان `catch_unwind` گرفته و اجرای Agent `failed` ثبت می‌شود،
  بدون کشتن Daemon. آداپتور Model Provider هم کامپوننت داخلی Runtime است،
  نه Plugin شخص ثالث In-Process؛ Provider تازه با کد داخلی و Review اضافه
  می‌شود، نه با بارگذاری کد بیرونی در فرایند Daemon.

## Consequences

- Invariant توسعه‌پذیری برای Tool عمومی کامل حفظ می‌شود و استثنای Built-in محدود و شفاف است؛
- سربار Process برای تبدیل‌های ریز داخلی پرداخت نمی‌شود؛
- خطر رشد Core با Allowlist، معیار پنج‌شرطی و ADR برای هر عضو جدید مهار می‌شود؛
- `panic = "unwind"` یعنی هزینه اندازه باینری و نبود بهینه‌سازی Abort پذیرفته شده است.

## جزئیات اجرایی

- فهرست Allowlist در کد و در سند هر دو نگه داشته می‌شود و ناهماهنگی آن‌ها تست دارد؛
- ورودی و خروجی Built-in همان Schema قرارداد Capability را دارد؛
- زمان اجرای Built-in سقف دارد و عبور از آن خطای نرمال‌شده برمی‌گرداند؛
  Built-in نمی‌تواند ساعت یا تصادفی بودن را خودش بخواند، هر دو ورودی‌اند.

## اسناد مرتبط

- [ADR 0001: هسته Rust](0001-rust-core.md)
- [ADR 0008: چهار Crate از روز اول](0008-three-crates-first.md)
- [مخزن و ساختار Crateها](../08-engineering/repository-and-crates.md)
- [ADR 0011: Agent اصلی تعیین‌شده توسط کاربر و مدل‌ها به‌عنوان Capability](0011-main-agent-and-model-capabilities.md)
