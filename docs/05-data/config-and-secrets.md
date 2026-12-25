# پیکربندی و Secret

**هدف این سند:** تفکیک Config غیرمحرمانه از Secret، پیکربندی Provider مدل و
کلید API آن در Keychain، Pinning محلی و قواعد تزریق و چرخش Secret.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. اصل تفکیک

Config و Secret دو دنیای جدا هستند و هرگز در یک فایل یا جدول نمی‌نشینند:

| | Config | Secret |
|---|---|---|
| نمونه | مسیر داده، سقف منابع، Policy، منطقه زمانی، Provider و مدل و Locality | Token، کلید API مدل، رمز عبور، Refresh Token |
| محل | فایل `config.toml` کاربر؛ جدول `config` فقط Snapshot مؤثر و Policy | فقط OS Keychain |
| در Backup | بله | خیر، هرگز |
| در Log و Audit | مقدار غیرحساس بله | هرگز، حتی ماسک‌شده جزئی |
| در Manifest و Package | فقط اعلام نیاز | هرگز |
| قابل مشاهده در CLI | بله | فقط نام و وجود یا عدم وجود |

هر مقداری که تردید در محرمانه بودنش هست، Secret محسوب می‌شود.

## ۲. Config

- منبع حقیقت Config فایل `config.toml` کاربر است؛ جدول `config` Snapshot مؤثر
  خواندنی است و منبع دوم نیست. نوشتن از CLI فایل را اتمیک به‌روز می‌کند.
- اولویت منابع از بالا به پایین: پرچم CLI، فایل `config.toml`، پیش‌فرض داخلی.
  متغیر محیطی `VEYTRON_*` فقط برای کلیدهای غیرحساس فهرست مجاز پذیرفته می‌شود؛
  کلید حساس مثل `data_dir` از Environment تغییر نمی‌کند و فقط پرچم صریح CLI
  آن را عوض می‌کند تا محیط آلوده داده را جابه‌جا نکند.
- هر کلید Config در یک Registry داخلی تعریف دارد: نام، نوع، پیش‌فرض، بازه مجاز
  و توضیح. کلید ناشناخته در فایل کاربر هشدار می‌دهد و نادیده گرفته می‌شود،
  نه اینکه بی‌صدا اعمال شود.
- تغییر Config در زمان اجرا فقط برای کلیدهای اعلام‌شده `hot` ممکن است؛ بقیه
  نیازمند Restart هستند و CLI این را صریح می‌گوید.
- Config هر Tool از Config Runtime جداست و در پوشه داده همان Tool می‌نشیند؛
  Tool به Config Runtime دسترسی خواندن ندارد.
- Policy و Grantها Config عادی نیستند؛ در جدول `policy` هستند و تغییرشان
  Audit دارد.
- `main_agent_id` و `fallback_agent_id` هم کلید Config نیستند و در
  `config.toml` جایی ندارند؛ تعیین Agent اصلی فقط از کانال تعاملی با
  احراز هویت مجدد سیستم‌عامل و در جدول `agent_designation` انجام می‌شود
  (سند Storage). کلیدی با این نام در فایل کاربر مثل کلید ناشناخته هشدار
  می‌دهد، نادیده گرفته می‌شود و رویداد Audit می‌سازد؛ ویرایش فایل راه
  دور زدن تعیین Agent اصلی نیست.

### ۲.۱ پیکربندی Provider مدل و Agent

مدل‌ها Capability سیستم‌اند (`llm.chat`، `llm.embed`، `llm.vision`،
`llm.transcribe`) و چند Provider می‌توانند هم‌زمان ثبت باشند: API سازگار
با OpenAI، Ollama یا مدل محلی دیگر و Providerهای بعدی. پیکربندی هر
Provider غیرمحرمانه و در `config.toml` است و فقط نام ارجاع Secret را
حمل می‌کند، هرگز مقدار کلید را:

```toml
[[model_providers]]
id = "cloud-main"
kind = "openai_compatible"
base_url = "https://provider.example/v1"
locality = "cloud"
secret_name = "api_key"        # فقط نام ارجاع Keychain، نه مقدار کلید
models = ["model-a"]
# traits: context window، modality، هزینه، تأخیر مورد انتظار

[[model_providers]]
id = "local-ollama"
kind = "ollama"
base_url = "http://127.0.0.1:11434"
locality = "local"
models = ["model-b"]
```

- `model_binding` هر Agent (سند Storage) به یک Provider و مدل مشخص یا به
  انتخاب‌گر `llm.*` ارجاع می‌دهد. Routing بر اساس ویژگی‌های اعلام‌شده
  (Context، Modality، هزینه، تأخیر، Locality و کلاس حریم خصوصی) قطعی و
  در `model_usage` ثبت‌شده است؛ انتخاب مدل تصمیم پنهان Agent نیست.
- کلید API هر Provider فقط در Keychain است (بخش ۳) و از Environment هم
  خوانده نمی‌شود: متغیرهایی مثل `OPENAI_API_KEY` در فهرست مجاز
  `VEYTRON_*` نیستند و نادیده گرفته می‌شوند. مسیر Legacy مبتنی بر
  Environment بخش ۴ برای کلید مدل مجاز نیست.
- کلید مدل هرگز وارد Context هیچ Agentای، از جمله Agent اصلی، نمی‌شود و
  در Prompt و System Prompt و خروجی Tool و Delegation و Log و Audit و
  Backup جایی ندارد. Agent از راه Capability `llm.*` نتیجه را می‌گیرد،
  نه کلید را؛ تزریق کلید فقط به فرایند Provider مدل است (بخش ۴). Agent
  خارجی که اعتبارنامه اختصاصی خودش را در Manifest اعلام کرده باشد آن را
  با فضای نام خودش می‌گیرد و آن هم وارد Context مدل نمی‌شود.

### ۲.۲ Pinning محلی (Local-Only)

- هر Agent و هر فراخوانی `llm.*` و پیش‌فرض سراسری می‌تواند
  `locality = "local_only"` داشته باشد. در این حالت Routing فقط Provider
  محلی روی همان دستگاه (فرایند محلی یا Loopback مثل Ollama) را انتخاب
  می‌کند؛ Endpoint راه دور، حتی در شبکه محلی، `local` محسوب نمی‌شود مگر
  کاربر صریحاً آن را با کلاس حریم خصوصی جدا ثبت کرده باشد و برچسب
  `locality` در Config به‌تنهایی Endpoint راه دور را محلی نمی‌کند.
- نبود Provider محلی در دسترس یعنی `model_unavailable` ساخت‌یافته یا صف،
  هرگز Fallback بی‌صدا به مدل ابری. تغییر Pin به حالت شل‌تر فقط با اقدام
  کاربر و Audit ممکن است؛ Agent نمی‌تواند Pin خودش را شل کند و
  Sub-Agent Pin سخت‌گیرانه‌تر زنجیره را به ارث می‌برد.
- واقعیت حساس (سند Knowledge) در Context مدل ابری فقط با Policy صریح
  می‌آید و برای Agent با Pin محلی اصلاً از دستگاه خارج نمی‌شود؛ ساخت
  Context پیش از ارسال، Locality Provider انتخاب‌شده را بررسی می‌کند و
  تغییر Routing به Locality دیگر یعنی بازبینی دوباره Context، نه ارسال
  همان متن به مقصد تازه.

## ۳. محل نگهداری Secret

| سیستم‌عامل | Keychain |
|---|---|
| Windows | Credential Manager |
| macOS | Keychain Services |
| Linux | Secret Service (libsecret)؛ در Headless و Raspberry Pi گزینه‌های زیر |

- نام ورودی Keychain: `veytron/<owner_id>/<tool_id>/<provider_instance_id>/<secret_name>`؛
  فضای نام هر Tool واقعاً جداست و دو Tool با Secret هم‌نام به یک ورودی نمی‌رسند.
  اشتراک صریح با Alias جدا مدل و در Audit ثبت می‌شود. کلید API مدل فضای
  نام خودش را دارد: `veytron/<owner_id>/model/<provider_instance_id>/api_key`
  و اعتبارنامه اختصاصی Agent خارجی:
  `veytron/<owner_id>/agent/<agent_id>/<secret_name>`؛ دو Provider مدل یا
  دو Agent با نام Secret یکسان هرگز به یک ورودی نمی‌رسند و اشتراک کلید
  بین دو Provider فقط با ارجاع صریح کاربر و ثبت در Audit ممکن است.
- نبود Secret Service محصول را متوقف نمی‌کند: systemd Credentials یا Kernel
  Keyring یا فایل رمزگذاری‌شده با کلید دستگاه و مجوز سخت‌گیرانه، هر کدام با سطح
  اعتماد پایین‌تر و نمایش صریح آن به کاربر. Fallback به فایل متنی ممنوع است و
  نبود هیچ گزینه‌ای یعنی `secret_unavailable` روشن.
- رمزنگاری در حالت سکون بر عهده رمزنگاری دیسک سیستم‌عامل است؛ SQLCipher
  گزینه بعدی است و جای Keychain را نمی‌گیرد.

## ۴. تزریق به فرایند Tool

1. Manifest نام Secretهای لازم را اعلام می‌کند.
2. هنگام نصب، کاربر مقدار هر Secret را وارد می‌کند یا به ورودی موجود Keychain
   ارجاع می‌دهد؛ مقدار در Package و Config نوشته نمی‌شود.
3. Secret هنگام نیاز از کانال احرازشده پروتکل یا Pipe و FD ناشناس به همان
   فرایند می‌رسد، با عمر کوتاه و Zeroize پس از مصرف و کنترل Copyها در Rust.
4. Secret در Command Line، فایل موقت و Environment نیست؛ مسیر Legacy مبتنی بر
   Environment فقط برای Tool قدیمی و با ریسک صریح مجاز است: خواندنی از
   `/proc/<pid>/environ` برای همان کاربر و ارث‌رسنده به فرزندان، و SDK باید
   بلافاصله آن را بخواند و Unset کند و فرزند با Environment پاک بسازد.
5. برای Instance Long-Lived، «فقط برای همان اجرا» ادعا نمی‌شود: Secret تا
   تحویل بعدی یا Restart معتبر است و چرخش و ابطال یعنی Restart اجباری Instance.

- Tool حق درخواست Secret اعلام‌نشده در زمان اجرا ندارد؛ درخواست آن خطای
  `policy_denied` و رویداد Audit است.
- دو Tool Secret مشترک ندارند، مگر کاربر صریحاً یک ورودی Keychain را به هر دو
  ارجاع دهد؛ این اشتراک در Audit ثبت می‌شود.

## ۵. چرخش و ابطال

- چرخش Secret از CLI و UI ممکن است: مقدار جدید در Keychain، Restart کنترل‌شده
  Providerهای مصرف‌کننده و ثبت در Audit بدون مقدار.
- OAuth Tokenها طبق سند آداپتور MCP یک بار Refresh خودکار دارند؛ شکست یعنی
  `auth_expired` و اقدام کاربر، نه حلقه تلاش.
- حذف Tool، Secretهای اختصاصی آن را با تأیید کاربر از Keychain پاک می‌کند؛
  نگه داشتن بی‌صاحب ممنوع است.
- نشت مشکوک: کاربر می‌تواند همه Secretهای یک Tool را یکجا باطل کند؛ Provider
  تا ورود مقدار جدید `unavailable` می‌ماند.
- چرخش کلید API مدل مثل بقیه Secretهاست: مقدار جدید در Keychain، Restart
  کنترل‌شده Instance Provider مدل و ثبت در Audit بدون مقدار؛ فراخوانی
  در حال انجام یا با کلید قبلی تمام می‌شود یا با خطای ساخت‌یافته قطع
  می‌شود، نه با کلید نیمه‌عوض‌شده. نبود کلید یعنی Provider مدل
  `unavailable` با دلیل `secret_unavailable` و Agent وابسته به آن
  `agent_unavailable` یا `model_unavailable` می‌دهد؛ Runtime قطعی و
  بقیه Providerها کار می‌کنند.
- حذف Provider مدل یا Agent، ورودی Keychain اختصاصی آن را با تأیید کاربر
  پاک می‌کند؛ نگه داشتن کلید بی‌صاحب ممنوع است.

## ۶. ماسک‌سازی و Log

- ماسک‌سازی ساخت‌یافته در مرز Log است و فهرست مقادیر خام Secret نگه داشته
  نمی‌شود تا با پاک‌کردن نسخه حافظه‌ای در تناقض نباشد: فیلدهای حساس Schema و
  الگوهای شناخته‌شده پوشانده می‌شوند و تطبیق دقیق مقدار فعال فقط در حافظه
  محافظت‌شده و فقط تا پایان عمر Provider انجام و Zeroize می‌شود. شکل‌های
  کدگذاری‌شده و شکسته‌شده Secret ممکن است از ماسک بگذرند و این محدودیت صریح است.
- پیام خطای Tool که Secret را برگرداند، ماسک‌شده ثبت می‌شود و خود این رخداد
  یک هشدار امنیتی برای کاربر تولید می‌کند.
- تست خودکار: Secret شناخته‌شده در هیچ فایل داده، Log، Backup و خروجی CLI
  یافت نشود.

## ۷. نمونه کلیدهای Config اصلی

| کلید | پیش‌فرض | Hot |
|---|---|---|
| `data_dir` | مسیر استاندارد سیستم‌عامل | خیر |
| `log_level` | `info` | بله |
| `audit_retention_days` | بدون حذف خودکار؛ چرخش و بایگانی | بله |
| `execution_journal_retention_days` | ۹۰ | بله |
| `default_invocation_deadline_s` | ۶۰ | بله |
| `max_concurrent_restarts` | ۴ | بله |
| `telemetry_opt_in` | `false` | بله |
| `llm_default_locality` | `any`؛ مقدار دیگر `local_only` | بله |
| `agent_max_delegation_depth` | ۳؛ بیشتر از ۳ پذیرفته نمی‌شود | خیر |
| `agent_max_parallel_delegations` | ۴ | بله |

Telemetry همیشه Opt-in و محلی است؛ پیش‌فرض خاموش و بدون آن هیچ داده‌ای از
دستگاه خارج نمی‌شود.

## ۸. نمونه جریان نصب Tool نیازمند Secret

1. کاربر Package را نصب می‌کند؛ Manifest نام `api_token` را اعلام کرده است.
2. نصب‌کننده Permission و Side Effect و نام Secret لازم را نشان می‌دهد.
3. کاربر مقدار را در فرم امن وارد می‌کند؛ مقدار مستقیم به Keychain می‌رود و
   در هیچ فایلی نوشته نمی‌شود.
4. اولین اجرا: مقدار از Keychain خوانده و از کانال احرازشده به همان فرایند می‌رسد.
5. حذف Tool: با تأیید کاربر ورودی Keychain همان Tool پاک می‌شود.

اگر کاربر در گام ۳ مقدار ندهد، Tool نصب می‌شود ولی Provider آن
`unavailable` با دلیل `secret_unavailable` است؛ نصب نصفه و خطای مبهم وجود ندارد.

### ۸.۱ نمونه جریان ثبت Provider مدل و Agent

1. کاربر Provider مدل را با `id` و `kind` و `base_url` و Locality و
   مدل‌ها در Config ثبت می‌کند؛ برای Provider ابری فرم امن کلید API را
   می‌گیرد و مقدار مستقیم به Keychain می‌رود.
2. کاربر Agent را با Manifest خودش ثبت می‌کند: `model_binding`، ارجاع
   System Prompt، Capabilityهای مجاز، سقف بودجه و حق Delegation و در
   صورت نیاز Pin محلی. در Manifest هیچ مقداری از کلید نیست.
3. تعیین Agent اصلی گام جدا و اختیاری است و فقط با کانال تعاملی و احراز
   هویت مجدد سیستم‌عامل انجام می‌شود؛ ثبت Agent به‌خودی‌خود آن را اصلی
   نمی‌کند و بدون این گام سیستم بدون Agent اصلی کامل کار می‌کند.
4. اولین فراخوانی `llm.chat`: Routing قطعی Provider را انتخاب و ثبت
   می‌کند، کلید از Keychain فقط به فرایند Provider می‌رسد و Agent فقط
   پاسخ مدل را در Context می‌بیند.

## ۹. معیار پذیرش

- جست‌وجوی رشته‌ای روی کل پوشه داده و Backup و Log هیچ Secret آزمایشی را نیابد.
- Tool بدون اعلام در Manifest نتواند Secret بگیرد، حتی با درخواست زمان اجرا.
- نبود Secret Service روی Linux Headless به گزینه جایگزین با سطح اعتماد
  اعلام‌شده برسد و هیچ فایل Secret متنی ساخته نشود.
- دو Tool با نام Secret یکسان به دو ورودی جدا برسند؛ تست فضای نام.
- چرخش Secret بدون Restart دستی کل Runtime اعمال شود.
- کلید API مدل در هیچ فایل Config و Context ساخته‌شده و ژورنال و Backup
  یافت نشود و Agent اصلی هم نتواند آن را از راه `llm.*` یا Delegation
  بیرون بکشد؛ تست نشت کلید از Context داشته باشد.
- Agent با Pin محلی هنگام خاموش بودن Provider محلی
  `model_unavailable` بدهد و هیچ درخواستی به Endpoint ابری نرود؛ تست
  شبکه داشته باشد.
- نوشتن `main_agent_id` در `config.toml` Agent اصلی را عوض نکند و هشدار
  و Audit بسازد.

## اسناد مرتبط

- [Storage](storage.md)
- [Backup و Migration](backup-and-migration.md)
- [Process Host](../04-integration/process-host.md)
- [آداپتور MCP](../04-integration/mcp-adapter.md)
- [Agent](../03-runtime/agent.md)
