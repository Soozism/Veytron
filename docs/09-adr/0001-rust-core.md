# ADR 0001: Rust Core

**هدف این سند:** انتخاب Rust به‌عنوان زبان Runtime Core و هزینه‌های پذیرفته‌شده آن را ثبت می‌کند.
**وضعیت:** Baseline v3.1 — 2026-12-24
**Status:** Accepted
**Date:** 2026-12-24
**Supersedes:** —
**یادداشت جایگزینی (2026-12-28):** اشاره‌های این ADR به Slint UI با
[ADR 0012](0012-gpui-desktop-ui.md) جایگزین شده‌اند؛ کتابخانه UI دسکتاپ GPUI
است، همان کتابخانه Veyhost. تصمیم Rust Core این ADR سر جایش می‌ماند.
**شرط بازبینی (Review condition):** اگر اکوسیستم Rust برای یک نیاز هسته‌ای (مثلاً MCP یا Slint)
پاسخ‌گو نباشد یا هزینه کامپایل/توسعه با داده واقعی از بودجه بگذرد، این تصمیم بازبینی می‌شود.

## Context

طرح اولیه Core را با Go در نظر گرفته بود. Veytron یک Daemon همیشه‌روشن روی ماشین کاربر
و Raspberry Pi است، قراردادهای تایپ‌دار Capability و Lifecycle دارد، با Slint UI هم‌مسیر است
و ایمنی هم‌زمانی برای آن حیاتی است. هیچ کدی هنوز وجود ندارد، پس هزینه مهاجرت صفر است.

## Decision

- Runtime Core با Rust و Tokio پیاده می‌شود؛
- دامنه خالص sync است و async فقط در لبه‌هاست: Host، Messaging، Agent و Runtime API؛
- انتخاب‌های اکوسیستم قفل‌اند: Tokio، `serde`، `schemars`، `tracing`، `clap`،
  `rmcp` و `thiserror`؛ `anyhow` فقط در لبه باینری؛
- Workspace از روز اول چهار Crate دارد (`core`، `runtime`، `sdk` و `cli` به‌صورت
  lib+bin)؛ جزئیات و معیار تفکیک در ADR 0008 است؛
- پروفایل Workspace روی `panic = "unwind"` قفل است تا `catch_unwind` در Built-inها
  (ADR 0007) معنا داشته باشد؛ `panic = "abort"` ممنوع است؛
- Go و Python زبان Tool و Connector می‌مانند و هیچ قرارداد عمومی به آن‌ها وابسته نیست؛
- MSRV در Workspace اعلام و در CI آزموده می‌شود.

## Consequences

مزایا:

- ایمنی حافظه و هم‌زمانی در سطح کامپایل و حذف کلاس بزرگی از Bugها؛
- قراردادهای تایپ‌دار و State Machine با انتقال‌های Exhaustive؛
- مصرف Idle کم، باینری مستقل بدون GC و شروع سریع؛
- هم‌زبانی با Slint و ابزارهای System-level و سیگنال قوی برای رزومه.

هزینه‌های پذیرفته‌شده:

- سرعت توسعه اولیه کمتر و زمان کامپایل بیشتر؛
- نبود ABI پایدار یعنی نبود Plugin بومی شخص ثالث، که در ADR 0007 مدیریت می‌شود؛
- ماتریس CI سنگین‌تر روی Windows MSVC، Linux و macOS و ARM64.

## اسناد مرتبط

- [مخزن و ساختار Crateها](../08-engineering/repository-and-crates.md)
- [ADR 0007: In-Process فقط Built-in](0007-in-process-builtin-only.md)
- [ADR 0008: چهار Crate از روز اول](0008-three-crates-first.md)
