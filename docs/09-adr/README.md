# Architecture Decision Records

**هدف این سند:** فهرست تصمیم‌های معماری قفل‌شده و قواعد ثبت تصمیم جدید را نگه می‌دارد.
**وضعیت:** Baseline v3.2 — 2026-12-25

## قواعد

- هر تصمیم مهم معماری یک ADR دارد؛ تصمیم بدون ADR در کد پیاده نمی‌شود؛
- پس از پیاده‌سازی، ADR پذیرفته‌شده ویرایش محتوایی نمی‌شود؛ تغییر تصمیم یعنی ADR جدید
  که در فیلد `Supersedes` به قبلی ارجاع می‌دهد و وضعیت قبلی `Superseded` می‌شود؛
- اصلاح Baseline پیش از اولین انتشار، با افزایش نسخه و تاریخ وضعیت مجاز است
  و باید در همین فهرست منعکس شود؛
- شماره‌ها ترتیبی‌اند و هرگز دوباره استفاده نمی‌شوند.

## قالب هر ADR

هر ADR دقیقاً همین ساختار را دارد؛ فیلدهای سربرگ اجباری‌اند و حذف نمی‌شوند:

```markdown
# ADR NNNN: <عنوان انگلیسی>

**هدف این سند:** <یک جمله>
**وضعیت:** Baseline vX.Y — YYYY-MM-DD
**Status:** Accepted | Superseded | Deprecated
**Date:** YYYY-MM-DD
**Supersedes:** — یا ADR NNNN
**شرط بازبینی (Review condition):** <چه رویداد یا شواهدی بازبینی را لازم می‌کند>

## Context
## Decision
## Consequences
## جزئیات اجرایی        (در صورت نیاز)
## اسناد مرتبط
```

## فهرست تصمیم‌ها

| شماره | عنوان | Status | Date | Supersedes |
|---|---|---|---|---|
| [0001](0001-rust-core.md) | Rust Core | Accepted | 2026-12-24 | — |
| [0002](0002-mcp-native-execution-layer.md) | MCP-Native Execution Layer | Accepted | 2026-12-24 | — |
| [0003](0003-policy-and-audit.md) | Policy and Audit | Accepted | 2026-12-24 | — |
| [0004](0004-event-delivery-semantics.md) | Event Delivery Semantics | Accepted | 2026-12-24 | — |
| [0005](0005-single-store-sqlite.md) | Single Store: SQLite | Accepted | 2026-12-24 | — |
| [0006](0006-native-protocol-framing.md) | Native Protocol Framing | Accepted | 2026-12-24 | — |
| [0007](0007-in-process-builtin-only.md) | In-Process Built-in Only | Accepted | 2026-12-24 | — |
| [0008](0008-three-crates-first.md) | Four Crates from Day One | Accepted | 2026-12-24 | — |
| [0009](0009-scheduler-time-semantics.md) | Scheduler Time Semantics | Accepted | 2026-12-24 | — |
| [0010](0010-remote-deferred-threat-model.md) | Remote Deferred, Threat Model Now | Accepted | 2026-12-24 | — |
| [0011](0011-main-agent-and-model-capabilities.md) | User-Designated Main Agent and Models as Capabilities | Accepted | 2026-12-25 | — (بازتعریف جزئی چارچوب Agent در Baseline) |
| [0012](0012-gpui-desktop-ui.md) | Desktop UI in GPUI, the Same UI Library as Veyhost | Accepted | 2026-12-28 | ارجاع‌های Slint در Baseline v3.2 |

## تصمیم‌های آینده محتمل

- انتخاب نهایی نام پس از بررسی GitHub و crates.io و دامنه؛
- ورود DuckDB یا Knowledge Graph بر اساس نیاز اندازه‌گیری‌شده؛
- Host مبتنی بر WASM برای Plugin شخص ثالث؛
- رمزنگاری دیتابیس با SQLCipher؛
- Relay و Sync چنددستگاهی.

هر کدام از این‌ها قبل از پیاده‌سازی ADR خودش را می‌گیرد و این فهرست به‌روز می‌شود.

در Baseline v3.2 (2026-12-25) ADR 0011 اضافه شد و ADRهای 0002 و 0003 با
تصمیم‌های Sampling از مسیر `llm.*` و Delegation Grant و Principal Chain
به‌روز شدند؛ برای ADRهای 0005 و 0006 و 0007 و 0009 و 0010 یادداشت کوتاه
v3.2 در همان سند ثبت شد. ADRهای 0001 و 0004 و 0008 در v3.2 دست نخورده‌اند.

در 2026-12-28 ADR 0012 اضافه شد: کتابخانه UI دسکتاپ GPUI است، همان کتابخانه
Veyhost، و ارجاع‌های Slint در Baseline v3.2 را جایگزین می‌کند؛ ADR 0001 فقط
یادداشت جایگزینی گرفت و تصمیم Rust Core آن سر جایش ماند.

## اسناد مرتبط

- [مخزن و ساختار Crateها](../08-engineering/repository-and-crates.md)
- [چک‌لیست پذیرش](../10-reference/acceptance-checklist.md)
- [ماشین‌های حالت](../10-reference/state-machines.md)
