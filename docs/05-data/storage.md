# Storage

**هدف این سند:** تعریف لایه داده Veytron بر پایه SQLite، مدل سازگاری Registry و Catalog،
رجیستری Agent و تعیین Agent اصلی، حسابداری Delegation و بودجه، ژورنال‌ها و Blob.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. تصمیم اصلی

در MVP فقط یک Store وجود دارد: SQLite با `rusqlite` در حالت WAL، به‌علاوه فایل
برای Blobهای بزرگ. DuckDB و Knowledge Graph و NATS تا وقتی نیاز اندازه‌گیری‌شده
ثابت نشود ساخته نمی‌شوند؛ معیار ورود هر کدام در بخش ۹ آمده است. چهار Store از
روز اول یعنی چهار مسئله Migration و Backup و سازگاری، و این هزینه قبل از محصول
پرداخته نمی‌شود.

هر رکورد اصلی از روز اول `owner_id` و `device_id` دارد، هرچند سیستم فعلاً
تک‌کاربره است؛ جدول‌های واسط آن را از رکورد والد به ارث می‌برند و Audit هم هر دو
را در رکورد و در Hash زنجیره دارد. افزودن چندکاربره بعداً نباید Migration
داده‌های موجود بخواهد.

## ۲. چیدمان روی دیسک

```text
<data_dir>/
├── veytron.db          # SQLite اصلی، WAL
├── veytron.db-wal
├── blobs/              # فایل‌های محتوا-آدرس‌دار با Hash
├── tools/<tool_id>/    # پوشه داده اختصاصی هر Tool
├── agents/<agent_id>/  # داده اختصاصی Agent خارجی؛ بدون Secret
└── backups/            # پشتیبان‌های محلی
```

- `data_dir` طبق قرارداد سیستم‌عامل است و کاربر می‌تواند آن را جابه‌جا کند؛
  مسیر مطلق داخل دیتابیس ذخیره نمی‌شود، فقط مسیر نسبی.
- مجوز پوشه داده ۰۷۰۰ در Unix و ACL محدود به کاربر جاری در Windows است.

## ۳. جدول‌های اصلی

| جدول | محتوا | نکته |
|---|---|---|
| `registry` | Descriptor Tool و Capability و Provider | منبع حقیقت؛ نسخه‌دار |
| `agents` | Agentهای ثبت‌شده توسط کاربر و Manifest آن‌ها | بخش ۳.۱؛ Agent داخلی/Core وجود ندارد |
| `agent_designation` | `main_agent_id` و `fallback_agent_id` | تک‌سطری به ازای هر مالک؛ بخش ۳.۱ |
| `agent_delegations` | هر Delegation بین Agentها و زنجیره Principal | بخش ۳.۲ |
| `budget_ledger` | دفتر Append-Only رزرو و تسویه بودجه | بخش ۳.۲ |
| `model_usage` | مصرف `llm.*` به ازای Provider و مدل و زنجیره Principal | بخش ۳.۲ |
| `policy` | قواعد allow/ask/deny و Grantها | جدا از Capability |
| `audit_journal` | رکورد Append-Only همه اجراها و تصمیم‌ها | Tamper-Evident با Anchor امضاشده |
| `execution_journal` | جزئیات هر Invocation و ورودی‌های امتیاز Resolver | نگهداری ۹۰ روز پیش‌فرض |
| `event_journal` | Eventهای پایدار و Offset Subscriberها | قابل پرس‌وجو |
| `workflow_runs` | وضعیت و ژورنال گام‌های Workflow | نسخه Graph قفل‌شده هر اجرا |
| `schedules` | برنامه‌های زمان‌بندی و سیاست اجرای از دست‌رفته | منطقه زمانی IANA |
| `facts` | واقعیت‌های حافظه با Provenance | سند Knowledge |
| `config` | تنظیمات غیرمحرمانه | Secret اینجا نیست |
| `schema_migrations` | نسخه و زمان هر Migration | بخش ۷ |

### ۳.۱ جدول `agents` و تعیین Agent اصلی

هیچ Agent داخلی یا Core در Runtime ساخته نمی‌شود و هیچ ردیف پیش‌فرضی در
`agents` نیست. هر Agent را کاربر ثبت می‌کند و به‌صورت Provider قابلیت
`agent.run` در Registry و Catalog دیده می‌شود؛ Agent خارجی فرایند Sandboxشده
مثل Tool است و Agent با حلقه داخلی (Built-in Agent Loop) هم فقط وقتی وجود
دارد که کاربر آن را با Manifest خودش ثبت کرده باشد. فیلدهای اصلی هر ردیف:

| فیلد | محتوا |
|---|---|
| `id`، `owner_id`، `device_id` | شناسه پایدار Agent و مالک و دستگاه ثبت‌کننده |
| `display_name` | نام نمایشی؛ یکتایی آن الزامی نیست، `id` ملاک ارجاع است |
| `manifest_version` و `manifest_hash` | نسخه و Hash Manifest ثبت‌شده |
| `provider_kind` و `provider_ref` | `builtin_loop` یا فرایند خارجی از پروتکل بومی |
| `model_binding` | ارجاع غیرمحرمانه به Provider و مدل، یا انتخاب‌گر `llm.*` |
| `system_prompt_ref` و Hash آن | ارجاع به Blob یا Config؛ خود Secret هرگز اینجا نیست |
| `allowed_capabilities` | مجموعه Capability مجاز، شامل `agent.run` فقط با حق Delegation |
| `budget_caps` | سقف Token و هزینه و گام و زمان، به ازای اجرا و دوره اختیاری |
| `delegation_rights` | `can_delegate`، سقف عمق (حداکثر ۳) و سقف Delegation موازی |
| `locality_pin` | `any` یا `local_only`؛ سند Config و Secret |
| `status` | `enabled` یا `disabled` یا `unavailable` با دلیل ساخت‌یافته |
| `version`، `created_at`، `updated_at` | نسخه خوش‌بینانه و زمان‌ها با منطقه زمانی |

- کلید API مدل و هر Secret دیگر ستون این جدول نیست؛ فقط نام ارجاع Keychain
  در پیکربندی Provider می‌نشیند (سند Config و Secret) و مقدارش هرگز در
  دیتابیس، Context یا ژورنال ذخیره نمی‌شود.
- ویرایش Manifest نسخه و Hash را عوض می‌کند و در Audit ثبت می‌شود؛ اجرای
  در حال انجام با نسخه قفل‌شده خودش تمام می‌شود، نه با Manifest نیمه‌ویرایش‌شده.

`agent_designation` به ازای هر `owner_id` دقیقاً یک ردیف دارد:

| فیلد | قاعده |
|---|---|
| `main_agent_id` | کلید خارجی به `agents` یا `NULL`؛ صفر یا یک Agent اصلی، نه بیشتر |
| `fallback_agent_id` | کلید خارجی به `agents` یا `NULL`؛ اختیاری و متفاوت از Agent اصلی |
| `designated_by` و `designated_at` و `auth_method` | فقط `user`، با کانال تعاملی و احراز هویت مجدد سیستم‌عامل |
| `version` | افزایش یکنواخت؛ تغییر هم‌زمان با تعارض نسخه رد می‌شود |

- تعیین یا تعویض یا حذف Agent اصلی و Fallback فقط با اقدام صریح کاربر از
  کانال تعاملی و احراز هویت مجدد سیستم‌عامل ممکن است و در همان تراکنش
  SQLite در Audit ثبت می‌شود. هیچ Agentای، از جمله خود Agent اصلی، نمی‌تواند
  خودش یا دیگری را تعیین کند و این مقدار کلید Config نیست تا با ویرایش فایل
  دور زده شود.
- `main_agent_id = NULL` وضعیت عادی و کامل است: Runtime قطعی، Workflow و
  Schedule بدون هیچ Agentای کار می‌کنند (LLM-Optional). نبود یا در دسترس
  نبودن Agent اصلی درخواست کاربر را در صف نگه می‌دارد یا با
  `agent_unavailable` ساخت‌یافته رد می‌کند؛ Fallback فقط موقت پاسخ می‌دهد،
  Agent اصلی نمی‌شود و Grantهای Agent اصلی را به ارث نمی‌برد.
- حذف Agentای که Agent اصلی یا Fallback است در همان تراکنش ارجاع مربوط را
  `NULL` می‌کند؛ ارجاع آویزان و ارتقای خودکار Fallback ممنوع است. غیرفعال
  کردن Agent اصلی تعیین را پاک نمی‌کند، ولی تا فعال‌سازی دوباره
  `agent_unavailable` می‌دهد تا کاربر خودش تصمیم بگیرد.

### ۳.۲ Delegation و حسابداری بودجه

| جدول | فیلدهای کلیدی |
|---|---|
| `agent_delegations` | `id`، `correlation_id`، `parent_run_id`، `delegator_agent_id`، `delegate_agent_id`، `principal_chain`، `depth`، سقف Sub-Budget تخصیص‌یافته، Hash وظیفه و ارجاع‌های Context، `status`، کد خطا، زمان شروع و پایان |
| `budget_ledger` | `id`، `correlation_id`، ارجاع اجرا یا Delegation، `agent_id`، نوع منبع (`tokens` یا `cost` یا `steps` یا `wall_time`)، نوع حرکت (`reserve` یا `commit` یا `release`)، مقدار و واحد و ارز، `idempotency_key` یکتا، زمان |
| `model_usage` | `correlation_id`، زنجیره Principal، `agent_id`، Capability (`llm.chat` و مانند آن)، Provider و مدل انتخاب‌شده، ویژگی‌های مبنای Routing و Locality، Token ورودی و خروجی، هزینه، تأخیر، وضعیت و کد خطا |

- هر Delegation پیش از شروع در `agent_delegations` ثبت می‌شود. `depth`
  قید دیتابیس حداکثر ۳ دارد، سقف موازی Manifest هم اعمال می‌شود و اگر
  `delegate_agent_id` از قبل در `principal_chain` فعال باشد Delegation با
  `delegation_cycle` رد می‌شود؛ هیچ‌کدام از این سه با درخواست Agent دور
  زده نمی‌شود.
- Sub-Budget از بودجه والد بریده می‌شود: رزرو فرزند در همان تراکنش از
  موجودی والد کم می‌شود و مجموع رزرو فرزندان هرگز از سقف والد و سقف
  Manifest فرزند، هر کدام کمتر است، بیشتر نمی‌شود. Writer Actor و تراکنش
  واحد جلوی مسابقه دو Delegation موازی برای خرج یک بودجه را می‌گیرد.
- حسابداری سه‌حرکته است: `reserve` پیش از فراخوانی مدل یا Tool، `commit`
  با مقدار واقعی پس از آن و `release` باقی‌مانده. برآورد هزینه نامطمئن با
  کران بالای اعلام‌شده رزرو می‌شود؛ عبور از سقف خطای `budget_exceeded`
  ساخت‌یافته است، نه ادامه بی‌صدا و نه صورتحساب غافلگیرکننده. تکرار با
  همان `idempotency_key` دوباره خرج نمی‌کند.
- هر فراخوانی `llm.*` یک ردیف `model_usage` دارد تا هزینه و Token به
  ازای هر حلقه زنجیره Principal (کاربر، Agent اصلی، Sub-Agent، Tool)
  قابل جمع و توضیح باشد؛ محتوای Prompt و پاسخ در این جدول نیست، فقط
  Hash و اندازه و فراداده، طبق قاعده ژورنال بخش ۵.
- نگهداری `agent_delegations` و `budget_ledger` و `model_usage` مثل
  Execution Journal پیش‌فرض ۹۰ روز است، مگر دوره بودجه بلندتر که تا
  پایان همان دوره می‌مانند؛ خود تعیین Agent اصلی در Audit بدون حذف
  خودکار می‌ماند.

## ۴. مدل سازگاری

- Registry منبع حقیقت است: SQLite به‌علاوه Snapshot درون‌حافظه پشت `RwLock`،
  با `registry_version` یکنواخت افزایشی.
- Catalog مدل خواندنی مشتق است و سازگاری نهایی دارد؛ هر پاسخ Catalog شماره
  `registry_version` مبنای خود را حمل می‌کند تا خواننده بداند چقدر عقب است.
- Provider Manager با الگوی Actor مالک وضعیت Instance است؛ خواننده Snapshot
  نسخه‌دار می‌بیند و هرگز وضعیت پاره‌پاره نمی‌بیند.
- نوشتن Registry و افزایش نسخه در یک تراکنش SQLite انجام می‌شود؛ Snapshot
  درون‌حافظه فقط بعد از Commit عوض می‌شود. ثبت و ویرایش و حذف Agent و تغییر
  `agent_designation` هم همین قاعده را دارند: تراکنش واحد با Audit و افزایش
  `registry_version`، تا Catalog هرگز Agent اصلیِ حذف‌شده یا دو Agent اصلی
  را نشان ندهد.
- Resolver تصمیم خود را با مقدار خام همه ورودی‌های امتیاز و نسخه Snapshot
  Registry و Snapshot سلامت در `execution_journal` ثبت می‌کند؛ انتخاب Provider
  با ژورنال قابل توضیح و بازسازی است، نه لزوماً قطعی در برابر ورودی زنده.
- مدل اتصال: یک Writer Actor روی Thread اختصاصی (`spawn_blocking` با سقف مشخص)
  و Connectionهای خواندنی جدا. `rusqlite` هرگز روی Tokio Worker اجرا نمی‌شود و
  قفل نوشتن در طول `await` نگه داشته نمی‌شود. روی هر Connection این‌ها صریح
  تنظیم و تست می‌شوند: `foreign_keys=ON`، `busy_timeout`، `wal_autocheckpoint`
  و رفتار `SQLITE_BUSY` با Retry محدود و خطای روشن.

## ۵. ژورنال‌ها و نگهداری

| ژورنال | نگهداری پیش‌فرض | حذف |
|---|---|---|
| Audit | بدون حذف خودکار؛ چرخش و بایگانی با Anchor | فقط با اقدام صریح کاربر و Tombstone |
| Execution | ۹۰ روز | خودکار، دسته‌ای روزانه |
| Event پایدار | تا تأیید همه Subscriberهای پایدار، سقف ۳۰ روز | بعد از سقف `offset_expired` و Dead Letter |

- Audit «غیرقابل ویرایش» نیست؛ **Tamper-Evident** است: هر رکورد Hash رکورد قبلی
  را دارد، Checkpointهای دوره‌ای با کلید دستگاه امضا و Head زنجیره در Keychain
  Anchor می‌شود تا بازنویسی کل زنجیره و حذف انتهای آن آشکار شود. پاک‌سازی مجاز
  Tombstone با آخرین Hash و تعداد رکورد نگه می‌دارد و هنگام شروع زنجیره بررسی می‌شود.
- پر شدن دیسک رفتار Fail-Closed دارد: اگر Audit نوشته نشود، اجرای نیازمند Audit
  شروع نمی‌شود و اعلان فوری به کاربر می‌رود؛ ادامه بی‌صدا بدون Audit ممنوع است.
- ژورنال اجرا دو مرحله‌ای است: رکورد Intent پیش از ارسال به Host و رکورد Outcome
  پس از آن؛ Crash بین این دو وضعیت `unknown` می‌سازد و Exactly-Once فقط برای
  گام Idempotent یا Keyed ادعا می‌شود.
- `correlation_id` در همه ژورنال‌ها مشترک است و زنجیره صدا زننده تا Tool را وصل می‌کند.
  زنجیره Principal کامل (کاربر، Agent اصلی، Sub-Agent، Tool) در رکوردهای
  Audit و Execution و Delegation ثبت می‌شود تا معلوم باشد هر عمل به نیابت
  از چه کسی و با بودجه چه کسی انجام شده است؛ Policy Sub-Agent اشتراک
  Policyهای زنجیره است و هرگز از والد شل‌تر نیست.
- محتوای ورودی و خروجی Invocation به‌صورت پیش‌فرض در ژورنال ذخیره نمی‌شود؛
  فقط Hash و اندازه و Schema. ذخیره محتوا انتخاب صریح کاربر به ازای هر Capability است.

## ۶. Blob

- داده باینری بزرگ‌تر از ۱ MiB داخل SQLite نمی‌رود؛ فایل در `blobs/` با نام
  Hash محتوایی (SHA-256) ذخیره و ارجاع آن Blob Handle است.
- Handle شامل Hash، اندازه و Media Type است؛ خواندن با بررسی Hash انجام می‌شود.
- Blob اول در Staging نوشته و `fsync` می‌شود، سپس Rename اتمیک و Sync
  دایرکتوری، و فقط بعد از آن ارجاع دیتابیس ثبت می‌شود تا قطع برق ارجاع به فایل
  ناقص نسازد. GC فقط Blob بدون ارجاع در Snapshot سازگار و قدیمی‌تر از Grace
  Period هفت‌روزه را پاک می‌کند تا با ساخت ارجاع مسابقه ندهد؛ Blob ارجاع‌شده از
  ژورنال تا پایان دوره نگهداری همان ژورنال می‌ماند.
- سقف پیش‌فرض یک Blob برابر ۱ GiB و سقف کل `blobs/` قابل تنظیم توسط کاربر است؛
  رسیدن به سقف خطای روشن می‌دهد، نه حذف بی‌صدا.

## ۷. Migration

- Migrationها نسخه‌دار، ترتیبی و فقط رو به جلو هستند؛ هر کدام در یک تراکنش.
- قبل از هر Migration روی دیتابیس موجود، پشتیبان خودکار گرفته می‌شود
  (سند Backup) و شکست Migration یعنی برگشت به همان پشتیبان و توقف روشن.
- Migration روی دیتابیس خالی و روی نسخه قبلی واقعی هر دو در CI تست می‌شوند.
- تغییر ناسازگار Schema بدون مسیر Migration داده موجود ممنوع است.

## ۸. کارایی و سقف‌ها

| مورد | بودجه |
|---|---|
| RSS Daemon در Idle | حداکثر ۶۰ MiB |
| CPU در Idle | کمتر از ۰٫۵٪ |
| Cold Start | حداکثر ۳۰۰ میلی‌ثانیه |
| سربار فراخوانی Capability محلی p95 | حداکثر ۵ میلی‌ثانیه |
| Dispatch رویداد p95 | حداکثر ۱۰ میلی‌ثانیه |
| حجم باینری | حداکثر ۴۰ MiB |

پروفایل Raspberry Pi 4 با ۴ GiB RAM مبنای همین بودجه‌هاست، ولی بودجه هر پلتفرم
جدا و با پروتکل اندازه‌گیری مشخص سنجیده می‌شود: تعریف دقیق RSS و مخرج CPU و
پنجره اندازه‌گیری و سخت‌افزار مرجع در سند Observability است و در CI فقط
Benchmark نسبی اجرا می‌شود، نه آستانه مطلق روی Runner اشتراکی.
دوام: تراکنش‌های Audit و Offset و Intent ژورنال با `synchronous=FULL` نوشته
می‌شوند تا قطع برق آن‌ها را از دست ندهد؛ بقیه نوشتن‌ها `NORMAL` و دسته‌ای‌اند و
این تفاوت صریح است. سربار فراخوانی با همین دو نوشتن سنجیده می‌شود و بودجه Pi
جدا از بودجه دسکتاپ است.

## ۹. معیار ورود Store جدید

DuckDB یا Knowledge Graph فقط وقتی اضافه می‌شود که هر سه شرط ثابت شود:
پرس‌وجوی واقعی محصول روی SQLite از بودجه کارایی عبور کند، نمونه اولیه روی داده
واقعی بهبود حداقل سه‌برابری نشان دهد، و هزینه Migration و Backup آن در ADR
پذیرفته شود. حدس و سلیقه معیار ورود نیست.

## ۱۰. معیار پذیرش

- کشتن اجباری Daemon و شبیه‌سازی قطع برق وسط نوشتن، دیتابیس را سالم و Registry
  را سازگار نگه دارد و رکورد Audit و Offset تأییدشده گم نشود.
- پاسخ Catalog همیشه `registry_version` داشته باشد و عقب‌ماندگی آن قابل مشاهده باشد.
- دست‌کاری یا حذف انتهای زنجیره Audit با Anchor امضاشده آشکار شود.
- Migration از نسخه قبلی روی داده واقعی‌نما در CI پاس شود.
- بودجه‌های بخش ۸ روی پروفایل Pi 4 اندازه‌گیری و گزارش شوند، نه فقط ادعا.
- نصب تازه هیچ ردیفی در `agents` و `main_agent_id` برابر `NULL` داشته باشد
  و Runtime قطعی بدون Agent کامل کار کند؛ تعیین Agent اصلی بدون احراز
  هویت مجدد سیستم‌عامل یا از طرف خود Agent رد و Audit شود.
- دو Delegation موازی نتوانند مجموعاً از بودجه والد بیشتر خرج کنند، عمق ۴
  و چرخه Delegation رد شوند و `budget_exceeded` پیش از خرج اضافه برگردد.
- حذف Agent اصلی ارجاع را در همان تراکنش `NULL` کند و Fallback خودکار
  Agent اصلی نشود.

## اسناد مرتبط

- [Knowledge و Context](knowledge-and-context.md)
- [پیکربندی و Secret](config-and-secrets.md)
- [Backup و Migration](backup-and-migration.md)
- [پروتکل بومی](../04-integration/native-protocol.md)
- [Agent](../03-runtime/agent.md)
