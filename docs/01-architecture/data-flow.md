# جریان داده

**هدف این سند:** مسیر دقیق درخواست اجرا، Event و داده حساس از ورود تا ثبت در ژورنال.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. جریان اجرای Capability

```text
Principal احرازشده + Trigger Source
  │ ۱. درخواست با شناسه یکتا و Deadline پیش‌فرض ۶۰ ثانیه
  ▼
Resolver ──► Snapshot Registry و سلامت ──► Provider انتخاب‌شده
  ▼
اعتبارسنجی ورودی با Schema همان Provider
  ▼
Policy ──► allow / ask / deny   (ask: Approval تعاملی گره‌خورده به Hash درخواست)
  ▼
ژورنال intent (Write-Ahead) ──► Host ──► Provider ──► اعتبارسنجی خروجی
  ▼
ژورنال outcome و Audit: تصمیم، انتخاب، Hash ورودی و خروجی، مدت، نتیجه
```

قواعد این مسیر:

- هیچ Principalای از این مسیر میان‌بر ندارد؛ Agent و Tool تودرتو هم دقیقاً همین راه را می‌روند.
- رد شدن توسط Policy هم رکورد ژورنال دارد.

## ۲. زنجیره Principal و واگذاری Agent

Agent داخلیِ Core وجود ندارد: کاربر چند Agent ثبت و یکی را Agent اصلی تعیین می‌کند (`main_agent_id`، صفر یا یک؛ تعیین فقط کاربر از کانال تعاملی + OS re-auth و Auditشده). هر Agent Provider قابلیت `agent.run` است (ورودی: وظیفه + ارجاع Context؛ خروجی: نتیجه + Artifact) و یا از پروتکل بومی در Process خارجیِ Sandboxشده مثل Tool اجرا می‌شود یا از Agent Loop داخلی، که خودش فقط از مسیر Executor به مدل و Tool می‌رسد.

```text
User ──درخواست──► Agent اصلی (agent.run)
                    │  واگذاری با زیربودجه بریده‌شده از بودجه خودش
                    ▼
                  زیر-Agent (agent.run) ──► Tool / llm.* / زیر-Agent دیگر
زنجیره Principal در هر رکورد ژورنال: user -> main -> sub -> tool
```

- هر رکورد ژورنال زنجیره کامل Principal و شناسه همبستگی ریشه را حمل می‌کند تا هر اقدام تا درخواست کاربر قابل ردیابی باشد.
- Policy زیر-Agent اشتراک Policy واگذارکننده و Policy خودش است، هرگز سست‌تر نیست؛ امتیاز Agent اصلی Grant محدود است، نه دور زدن Policy. Agent اصلی نمی‌تواند Policy را عوض کند، خودش یا دیگری را Agent اصلی کند، Workflow ثبت کند (فقط پیش‌نویس برای تأیید کاربر) یا اقدام خودش را تأیید کند.
- واگذاری زیربودجه توکن/هزینه/گام/زمان از بودجه واگذارکننده می‌بُرد؛ عمق حداکثر ۳، چرخه پیش از اجرا رد (`delegation_cycle`) و واگذاری موازی سقف صریح دارد. تمام‌شدن زیربودجه `budget_exceeded` ساخت‌یافته است.
- بدون Agent اصلی، Runtime قطعی (Schedule، Workflow، اجرای مستقیم Capability) کامل کار می‌کند. Agent اصلیِ ازدسترس‌خارج یعنی صف محدود یا `agent_unavailable` ساخت‌یافته برای درخواست کاربر؛ Scheduleها و Workflowها بی‌اثر ادامه می‌یابند و Fallback فقط با تعیین کاربر است.

مدل‌ها Capabilityهای فضای نام `llm.*`‌اند (`llm.chat`، `llm.embed`، `llm.vision`، `llm.transcribe`) با چند Provider هم‌زمان (ابری OpenAI-compatible، Ollama محلی، دیگران). هر Agent یا Model Binding اعلام‌شده دارد یا `llm.*` صدا می‌زند. مسیریابی Provider بر اساس Trait اعلام‌شده (Context، Modality، هزینه، تأخیر، Locality/کلاس حریم خصوصی) قطعی و در ژورنال ثبت‌شده است؛ پین Local-only ممکن است. کلید Provider در Keychain می‌ماند و هرگز وارد Context نمی‌شود و حساب توکن/هزینه به ازای زنجیره Principal ثبت می‌شود.
- نسخه Snapshot Registry و سلامت، امتیاز نامزدها، نرخ خطای منتسب به Provider، وضعیت Instance و Tie-break ثبت می‌شوند تا انتخاب قابل توضیح باشد.
- اگر ژورنال قابل نوشتن نباشد، اجرا شروع نمی‌شود.

## ۳. جریان Event

| مرحله | رفتار |
|---|---|
| انتشار | ناشر Event با `event_id` الزامی، زمان UTC، `publisher_epoch` و شماره توالی خودش می‌فرستد |
| ثبت | Event در ژورنال Event ذخیره و فقط پس از Commit پایدار با `event_ack` تأیید می‌شود |
| توزیع | Event Bus بر اساس اشتراک‌ها تحویل می‌دهد |
| اشتراک پایدار | حداقل یک‌بار، Offset به ازای مشترک و موضوع و ناشر، ادامه پس از Restart |
| اشتراک موقت | حداکثر یک‌بار، صف محدود، Drop قدیمی‌ترین و Gap صریح در شماره توالی |
| ترتیب | FIFO به ازای هر ناشر؛ ترتیب سراسری تضمین نمی‌شود |

مصرف‌کننده پایدار کند صف دیسکی دارد و Backpressure به ناشر برنمی‌گردد؛ پس از سقف تلاش Event به Dead-Letter می‌رود و Offset جلو می‌رود. عبور Offset از افق نگهداری خطای صریح `offset_expired` است و شناسه‌های دیده‌شده برای حذف تکراری در همان افق نگهداری می‌شوند.

## ۴. بیدار شدن Workflow با Event

مسئله کلاسیک از دست رفتن بیداری این‌طور حل می‌شود:

۱. Workflow Runner علاقه را با `wait_id` و Offset شروع ژورنال ثبت می‌کند.
۲. بعد ژورنال Event را فقط از همان Offset به بعد بررسی می‌کند تا Event قدیمی انتظار تازه را ارضا نکند.
۳. تحویل زنده و یافته ژورنال با `wait_id` و کلید Idempotency گام یکی می‌شوند تا گام دقیقاً یک‌بار ادامه یابد.

ترتیب «ثبت علاقه قبل از بررسی وضعیت» Invariant است و برعکس آن باگ محسوب می‌شود.

## ۵. جریان داده حساس

| داده | مسیر مجاز | مسیر ممنوع |
|---|---|---|
| Secret | Keychain به Process مقصد از IPC احرازشده یا FD | Manifest، Config، ژورنال، لاگ و Environment پیش‌فرض |
| ورودی Invocation | Principal به Provider از مسیر Executor | دسترسی مستقیم Provider به منبع داده |
| خروجی Tool | Provider به Caller و ژورنال | تفسیر به‌عنوان دستور توسط Agent یا Workflow |
| Fact | منبع با Provenance به Store | ثبت گفته مدل بدون Quarantine |
| Blob باینری | فایل با هش محتوا و ارجاع Handle | داخل قاب پیام پروتکل |
| کلید Provider مدل | Keychain به Provider مدل مقصد | Context مدل و Agent، Manifest، ژورنال و لاگ |
| Context ارسالی به مدل ابری | فقط داده‌ای که Policy و کلاس حریم خصوصی اجازه می‌دهد؛ Local-only یعنی فقط Provider محلی | ارسال خاموش به Provider ابری برخلاف پین کاربر |
| System Prompt و Manifest Agent | Agent Registry با ارجاع نسخه‌دار | تغییر توسط خود Agent یا زیر-Agent |

ژورنال پیش‌فرض Hash و Metadata ثبت می‌کند، نه Payload کامل. هر جا Payload لازم است سقف اندازه دارد و Redaction هم با برچسب Schema و هم با الگوی Secret انجام می‌شود، چون خروجی Tool شخص ثالث ممکن است داده حساس پیش‌بینی‌نشده برگرداند. نگهداری ژورنال ۹۰ روز با حذف و Export صریح کاربر است و خود ژورنال دارایی حساس محسوب می‌شود.

## ۶. پروتکل بومی روی سیم

تنها پروتکل بومی Veytron این مشخصات را دارد:

| ویژگی | تصمیم |
|---|---|
| Framing | Length-Delimited JSON با طول ۴ بایتی Big-Endian |
| سقف قاب | ۱۶ MiB پس از احراز همتا؛ قاب کنترلی پیش از احراز حداکثر ۶۴ KiB و تخصیص حافظه فقط پس از بررسی طول و احراز |
| مذاکره نسخه | در Handshake؛ نسخه ناسازگار یعنی Provider در دسترس نیست |
| لغو و مهلت | پیام Cancel و Deadline در هر درخواست |
| Stream | Handle جدا با Backpressure مبتنی بر Credit |
| Transport | Unix Socket یا Windows Named Pipe با ACL کاربر |

NATS در نسخه اول وجود ندارد و اگر بیاید Adapter است، نه هویت معماری.
Event Bus داخلی هم Transport بیرونی محسوب نمی‌شود.

## ۷. نگاشت MCP در جریان داده

| مفهوم MCP | نگاشت Veytron |
|---|---|
| Tool | Capability از نوع Invocation |
| Resource | Capability یکتا برای هر Resource یا Template با Allowlist دقیق URI و Policy بر اساس الگوی URI |
| Prompt | قالب Prompt برای Agent؛ Capability نیست |
| Sampling | پیش‌فرض رد؛ در صورت اجازه Policy صریح از مسیر Capability مدل `llm.*` با همان مسیریابی ثبت‌شده و حساب هزینه زنجیره Principal؛ در MVP بدون Tool و با `includeContext = none` |
| Elicitation | پرسش از کاربر، جدا از Approval داخلی؛ حالت URL با نمایش دامنه و رضایت صریح |
| خطا و Timeout و لغو | نرمال‌سازی به کاتالوگ خطای Veytron |

نسخه‌های پشتیبانی‌شده MCP و قابلیت هر نسخه در سند آداپتور قفل است؛ Annotation هرگز ورودی امنیتی نیست و Provider نامطمئن پیش‌فرض مخرب و خارجی و غیر Idempotent است. توکن OAuth در Keychain می‌ماند، نه در Config، و Blob Handle فقط پروتکل بومی است؛ در MCP داده باینری Base64 با سقف روشن دارد.

## ۸. سازگاری خواندن

- نوشتن Registry اول در SQLite و بعد انتشار Snapshot نسخه‌دار است؛ تغییر نسخه بازسازی Catalog را Trigger می‌کند.
- Catalog از یک نسخه مشخص Registry ساخته می‌شود، همان نسخه را اعلام می‌کند و نمای آن به ازای Principal با Policy فیلتر می‌شود.
- Principal حساس به تازگی نسخه را بررسی می‌کند؛ کهنگی یعنی تازه‌سازی و Capability ناپدیدشده خطای صریح است، نه حدس.

## ۹. سناریوی شکست در جریان

| شکست | نتیجه قابل مشاهده |
|---|---|
| Provider وسط اجرا می‌میرد | خطای ساخت‌یافته، ژورنال کامل، Restart با Backoff |
| Approval رد می‌شود | Workflow بدون اثر جانبی جدید متوقف؛ گام‌های قبلی جبران یا صریح گزارش می‌شوند |
| دیسک هنگام نوشتن ژورنال پر است | اجرا متوقف و خطا به کاربر گزارش می‌شود |
| Event تکراری تحویل می‌شود | مصرف‌کننده با `event_id` در افق نگهداری آن را بی‌اثر می‌کند |
| Agent اصلی تعیین نشده است | مسیر قطعی کامل؛ درخواست مدل‌محور خطای ساخت‌یافته روشن می‌گیرد |
| Agent اصلی وسط درخواست از دسترس خارج می‌شود | صف محدود یا `agent_unavailable`؛ Schedule و Workflow بی‌اثر؛ Fallback فقط با تعیین کاربر |
| واگذاری چرخه‌ای یا عمیق‌تر از ۳ | رد پیش از اجرا با `delegation_cycle` و ثبت زنجیره در ژورنال |
| زیربودجه تمام می‌شود | `budget_exceeded` ساخت‌یافته؛ هزینه انجام‌شده در دفتر بودجه و ژورنال می‌ماند |
| Provider مدل در دسترس نیست | `model_unavailable` ساخت‌یافته؛ Provider جایگزین فقط طبق مسیریابی قطعی ثبت‌شده و Policy |

## ۱۰. ردیابی یک درخواست

هر Invocation با یک شناسه همبستگی در همه مراحل دیده می‌شود:

| مرحله | رکورد |
|---|---|
| ورود درخواست | شناسه، زنجیره Principal (`user -> main -> sub -> tool`)، Trigger، Capability و Deadline |
| واگذاری Agent | واگذارکننده و گیرنده، عمق، زیربودجه بریده‌شده و مصرف نهایی |
| فراخوانی مدل `llm.*` | Provider انتخاب‌شده، Traitها و دلیل مسیریابی، توکن و هزینه به ازای زنجیره |
| تصمیم Policy | نتیجه و دلیل و Approval احتمالی |
| انتخاب Provider | Snapshot نسخه و ورودی‌های امتیاز |
| اجرا | مدت، وضعیت نهایی و خطای ساخت‌یافته |
| خروجی | نتیجه یا ارجاع Blob با هش |

کاربر با همان شناسه از CLI کل مسیر را می‌بیند؛ هیچ مرحله‌ای جعبه سیاه نیست.

## اسناد مرتبط

- [مدل کامپوننت‌ها](component-model.md)
- [مدل هم‌زمانی](concurrency-model.md)
- [زمینه سیستم](system-context.md)
- [واژه‌نامه](../00-overview/glossary.md)
