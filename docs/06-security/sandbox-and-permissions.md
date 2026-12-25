# Sandbox و مجوزها

**هدف این سند:** تعریف لایه Policy، Grantهای مسیر و شبکه، Sandbox هر سیستم‌عامل، مدیریت Secret و رفتار Approval.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. جدایی Capability از Policy

Capability قرارداد عملکردی است: چه کاری، با چه ورودی/خروجی و چه Side Effect.
Policy قرارداد امنیتی است: چه کسی، در چه شرایطی، اجازه اجرای آن را دارد.
این دو هرگز در یک فیلد ادغام نمی‌شوند و Tool نمی‌تواند Policy خودش را تعریف کند؛
Manifest فقط «درخواست Grant» اعلام می‌کند و تصمیم نهایی با کاربر و Policy است.

## ۲. مدل تصمیم Policy

هر اجرا یک تصمیم از میان `allow | ask | deny` می‌گیرد، بر اساس ترکیب Capability و
**Principal احرازشده** (`User | Agent | Workflow-run | Tool | Remote`)؛ Agent اصلی
(Main Agent) و Sub-Agent هر دو Principal از نوع Agent‌اند و ستون Agent ماتریس برای
هر دو یکی است، چون Agent اصلی Grant دامنه‌دار دارد، نه معافیت از Policy. Trigger source
(Schedule یا Event یا دستی) جدا ثبت می‌شود و هویت جعلی نمی‌سازد. احراز Principal روی IPC
با توکن نشست ۲۵۶‌بیتی و تطبیق PID همتاست؛ ادعای نقش بدون توکن رد می‌شود.
ماتریس زیر ستون Schedule/Event را برای Workflow-run زمان‌بندی‌شده یا رویدادی نشان می‌دهد.

پیش‌فرض‌ها بر اساس `side_effect` قابلیت:

| side_effect | User | Schedule/Event | Workflow | Agent | Remote |
|---|---|---|---|---|---|
| `none` | allow | allow | allow | allow | ask |
| `read` | allow | allow | allow | ask | ask |
| `write` | allow | ask | ask | ask | ask |
| `external` | ask | ask | ask | ask | deny |
| `destructive` | ask | deny | ask | ask | deny |

قواعد ثابت، بدون استثنا:

- `deny` همیشه بر `allow` غلبه می‌کند؛ ترتیب ارزیابی: deny، سپس ask، سپس allow.
- Agent و Remote هرگز نمی‌توانند تصمیم `ask` یا `deny` مربوط به خودشان را تغییر دهند.
- تغییر Policy و ثبت یا ویرایش Workflow فقط با کنش مستقیم کاربر در TTY تعاملی یا UI
  خود Veytron و احراز مجدد سیستم‌عامل ممکن است و در Audit ثبت می‌شود؛ فرمان تغییردهنده
  CLI بدون TTY رد می‌شود تا Agent یا بدافزار هم‌کاربر نتواند خودش را تأیید کند.
- Approval به `hash(capability, provider, input, grant_version, policy_version)` گره
  خورده است؛ Retry روی Provider دیگر یا تغییر ورودی و Grant یعنی تأیید تازه.
- دامنه Approval یک شیء Grant صریح است که به کاربر نشان داده می‌شود (پیشوند مسیر
  Canonical، دامنه، یا ورودی دقیق)، نه تطبیق مبهم JSON. «Session» یعنی تا Restart
  Daemon یا ۸ ساعت، هر کدام زودتر. Approval دائمی برای `destructive` وجود ندارد.
- Workflow ثبت‌شده توسط کاربر هنگام ثبت، گام‌های حساس را با ورودی و مسیر مشخص یک‌بار
  تأیید می‌کند؛ اجرای زمان‌بندی‌شده داخل همان دامنه `allow` است و هر انحراف دوباره `ask` می‌شود.
- قاعده جریان داده: ترکیب خواندن مسیر حساس با گام `external` یا نوشتن در مسیر مشترک در
  یک Workflow نیازمند `ask` است، حتی اگر هر گام جدا `allow` باشد؛ مرز واقعی Grant است
  و خروجی Provider دارای Grant شبکه جداگانه آزموده می‌شود.
- اگر کاربر در دسترس نباشد (بدون UI فعال)، `ask` پس از ۱۲۰ ثانیه به رد تبدیل می‌شود،
  نه به اجازه.
- تعیین، جایگزینی یا حذف Agent اصلی فقط با کنش مستقیم کاربر در کانال تعاملی و
  احراز مجدد سیستم‌عامل ممکن است و در Audit ثبت می‌شود؛ هیچ Agentی نمی‌تواند
  خودش یا دیگری را Agent اصلی کند، Policy را تغییر دهد، Workflow ثبت کند (فقط
  پیش‌نویس پیشنهاد می‌دهد) یا عمل خودش و Sub-Agentهایش را تأیید کند.

### Delegation و اشتراک Grantها

- هر Agent یک Manifest دارد با مجموعه Capability مجاز (Allowed Capability Set)،
  سقف بودجه و حق Delegation؛ بیرون از این مجموعه هیچ اجرایی برای آن Agent ممکن نیست.
- Policy و Grant Sub-Agent **اشتراک** Policy و Grant والد و Manifest خودش است و
  هرگز از والد شل‌تر نمی‌شود: Delegation نمی‌تواند Capability، مسیر، دامنه شبکه
  یا بودجه‌ای بدهد که والد ندارد. هر انحراف از اشتراک دوباره `ask` یا `deny` است.
- هر Delegation یک Sub-Budget (Token، هزینه، گام، زمان) دارد که از بودجه والد
  بریده می‌شود؛ مجموع مصرف همه فرزندان از بودجه والد بیشتر نمی‌شود و حسابداری
  هزینه به ازای زنجیره Principal (`user -> main -> sub -> tool`) انجام می‌شود.
- سقف عمق Delegation برابر ۳ است، تشخیص چرخه روی زنجیره Principal انجام می‌شود
  (`delegation_cycle`) و سقف Delegation موازی per Agent و per درخواست وجود دارد.
- تأیید یک Delegation تأیید عمل‌های حساس داخل آن نیست؛ هر `write` و بالاتر در
  هر عمقی Approval جدا می‌خواهد.

## ۳. Grant مسیر و شبکه

هر Tool بیرونی یک مجموعه Grant صریح دارد که هنگام نصب از Manifest پیشنهاد و
توسط کاربر تأیید می‌شود. Process Agent خارجی هم دقیقاً همین Grantها را می‌گیرد و
Manifest آن علاوه بر این‌ها مجموعه Capability مجاز، سقف بودجه و حق Delegation را
اعلام می‌کند؛ هرچه در Manifest اعلام نشده، داده نمی‌شود:

| Grant | شکل | پیش‌فرض |
|---|---|---|
| خواندن مسیر | فهرست پوشه‌های مجاز، فقط خواندن | هیچ مسیری |
| نوشتن مسیر | فهرست پوشه‌های مجاز، خواندن و نوشتن | فقط پوشه داده خود Tool |
| شبکه خروجی | Allowlist دامنه و پورت | بدون شبکه |
| شبکه ورودی (Listen) | پورت مشخص روی localhost | ممنوع |
| دستگاه | دوربین، میکروفون، موقعیت | ممنوع، Approval هر بار |
| Clipboard | خواندن/نوشتن جدا | ممنوع |

- Canonical‌سازی مسیر فقط تجربه کاربری و نمایش Grant است، نه مرز امنیتی؛ مسابقه
  Symlink و Junction و نام کوتاه 8.3 و ADS و مسیر `\\?\` در ویندوز و Hardlink
  بررسی مسیر را دور می‌زنند. محصورسازی واقعی فقط با Sandbox سیستم‌عامل است و این
  حالت‌ها تست پذیرش دارند.
- پوشه داده هر Tool با کلید جدا در Keychain رمز می‌شود تا در حالت Sandbox تنزل‌یافته، Tool دیگر داده آن را در حالت سکون نخواند.
- پوشه خانه کاربر، `.ssh`، پروفایل مرورگر و پوشه داده Toolهای دیگر هرگز به‌صورت
  پیش‌فرض در Grant نیستند و افزودن آن‌ها هشدار صریح می‌خواهد.
- Grant شبکه با نام دامنه است، نه IP خام، و فقط از **Egress Proxy نزد Daemon** اعمال
  می‌شود: Tool به Proxy محلی وصل می‌شود، Daemon خودش Resolve و Connect می‌کند و IP
  مقصد را در لحظه اتصال اعتبارسنجی می‌کند؛ آدرس خصوصی ممنوع است مگر Grant صریح
  localhost. اتصال مستقیم Tool به شبکه در Sandbox بسته است، پس TOCTOU بررسی و اتصال
  وجود ندارد. پروتکل غیر HTTP فقط از مسیر SOCKS همان Proxy با همان Allowlist می‌گذرد؛
  پروتکلی که از Proxy نمی‌گذرد، Grant شبکه ندارد.

## ۴. Sandbox هر سیستم‌عامل

Process Isolation به‌تنهایی امنیت نیست؛ هر Tool بیرونی با این محدودیت‌ها اجرا می‌شود:

### Windows

- **AppContainer برای Tool شخص ثالث اجباری است** و ستون واقعی محصورسازی فایل و شبکه است؛
  Job Object فقط سقف منابع و کشتن درخت را می‌دهد و به‌تنهایی هیچ محدودیت فایل یا شبکه‌ای
  ندارد. هزینه سازگاری AppContainer صریح اعلام می‌شود: دسترسی Registry و Named Pipe
  محدود است و بعضی Toolهای Win32 بدون Capability SID کار نمی‌کنند.
- جایگزین فقط برای Tool رسمی ناسازگار: Restricted Token به‌همراه ACL پوشه داده و
  قاعده WFP/Firewall برای بستن خروجی مستقیم؛ این حالت در UI «Sandbox تنزل‌یافته» برچسب می‌خورد.
- Named Pipe با ACL محدود به کاربر جاری، توکن نشست و تطبیق PID همتا.
- Working Directory محدود به پوشه داده Tool؛ Environment فقط از Allowlist.

### Linux

- **Landlock خط مبنای محصورسازی مسیر است**، چون بدون root و روی توزیع‌های رایج در دسترس است.
- cgroups v2 برای سقف CPU و حافظه و تعداد Task، هرجا Delegation به نشست کاربر ممکن باشد.
- Namespaceهای mount و network و pid هرجا User Namespace بدون root فعال باشد؛ شبکه فقط
  از مسیر Egress Proxy و وقتی Grant شبکه وجود دارد.
- `no_new_privs` و پروفایل seccomp مشخص و نگه‌داری‌شده برای Tool شخص ثالث، با تست
  روی Runtimeهای Python و Node تا پروفایل عمومی آن‌ها را نشکند.
- Unix Socket با مجوز `0600` در پوشه Runtime کاربر.

### macOS

- برای باینری دلخواه شخص ثالث **ادعای Sandbox فایل‌سیستم وجود ندارد**: Seatbelt منسوخ و
  مستندنشده است و App Sandbox فقط برای برنامه Bundleشده و امضاشده با Entitlement کار
  می‌کند، نه Process دلخواه با مسیر Grant پویا. Tool روی macOS با برچسب صریح
  «بدون محصورسازی مسیر» نصب می‌شود و Grant حساس نیازمند تأیید جدا است.
- Socket با مجوز `0600`؛ Keychain برای Secret؛ سقف منابع با سازوکارهای موجود و محدودیتشان اعلام می‌شود.

Process Agent خارجی در هر سه سیستم‌عامل دقیقاً مثل Tool شخص ثالث در Sandbox اجرا
می‌شود و برچسب سطح واقعی Sandbox را می‌گیرد؛ Agent Loop داخلی Daemon دسترسی
مستقیم IO و شبکه ندارد و فقط از مسیر Policy، Catalog و قابلیت‌های `llm.*` عمل
می‌کند، پس نبود Sandbox برای آن به معنای دسترسی آزاد نیست.

سیاست حالت تنزل‌یافته per-Primitive مشخص است، نه هشدار کلی: نبود AppContainer یا Landlock
برای Tool شخص ثالث یعنی رد نصب، مگر کاربر صریحاً حالت تنزل‌یافته را با برچسب روشن بپذیرد؛
نبود cgroup یا Namespace یعنی هشدار و ادامه با سقف‌های جایگزین. سطح واقعی Sandbox هر Tool
در UI، Audit و خروجی `doctor` دیده می‌شود؛ سکوت ممنوع است.

## ۵. محدودیت منابع و Supervision

| محدودیت | پیش‌فرض | رفتار هنگام نقض |
|---|---|---|
| حافظه هر Tool | ۵۱۲ MiB | کشتن Process، خطای ساخت‌یافته، ثبت Audit |
| CPU پایدار | ۵۰٪ یک هسته | Throttle سپس کشتن پس از ۶۰ ثانیه |
| زمان اجرای Invocation | ۶۰ ثانیه پیش‌فرض (قابل تنظیم per Capability)؛ انتظار Approval جدا و جزو Deadline نیست | Cancel، سپس Kill پس از ۵ ثانیه مهلت |
| حجم خروجی | فریم ۱۶ MiB، Blob با Handle | رد پیام، خطای پروتکل |
| Restart | Backoff از ۱ تا ۶۰ ثانیه، حداکثر ۵ بار در ۱۰ دقیقه | Circuit Breaker و وضعیت Failed |

- اجرای سقف‌ها per-OS است و معادل‌سازی نمی‌شود: CPU Rate در Job Object ویندوز،
  `cpu.max` در cgroups لینوکس با Polling Daemon برای Kill پس از مهلت، و در macOS
  فقط سازوکارهای موجود با محدودیت اعلام‌شده. سقف حافظه ۵۱۲ MiB برای Tool مدل‌محور
  قابل افزایش per-Tool با تأیید کاربر است.
- کشتن همیشه درخت Process را شامل می‌شود، نه فقط Process اصلی. لغو یک Invocation روی
  Instance مشترک Long-Lived فقط همان درخواست را قرنطینه می‌کند و Process مشترک را نمی‌کشد.
- Restart Storm با Circuit Breaker مهار می‌شود؛ بازگشت خودکار فقط پس از
  ۵ دقیقه آرامش یا کنش کاربر.

## ۶. Secretها

- Secret فقط در OS Keychain نگهداری می‌شود (Windows Credential Manager،
  macOS Keychain، Secret Service در Linux).
- تحویل Secret فقط از IPC احرازشده یا FD به همان Process و فقط Secretهای اعلام‌شده
  در Manifest و تأییدشده توسط کاربر؛ هرگز در آرگومان خط فرمان. Environment فقط مسیر
  Legacy برای Tool ناسازگار است، با ریسک صریح ارث‌بری فرزندان و خوانایی از
  `/proc/<pid>/environ` و الزام پاک‌سازی پس از خواندن.
- نام ورودی Keychain شامل `tool_id` است تا دو Tool هم‌نام Secret مشترک نگیرند.
- Secret در Manifest، Config، Log، Audit و پیام خطا ممنوع است؛ Redaction ساخت‌یافته
  در مرز Log انجام می‌شود و مقدار خام Secret برای ماسک‌سازی در حافظه نگه داشته نمی‌شود؛
  شکل‌های Encodeشده Secret محدودیت شناخته‌شده این کنترل‌اند.
- عمر Secret روی Instance Long-Lived تا Restart آن است؛ ابطال Secret یعنی Restart اجباری Instance.
- OAuth Token مربوط به MCP Server هم Secret است و همین قواعد را دارد.
- کلید Provider مدل هم Secret است: فقط در Keychain، با نام شامل `provider_id`، و
  هرگز وارد Context، Prompt، ورودی Tool یا خروجی `llm.*` نمی‌شود. فراخوانی مدل را
  Daemon انجام می‌دهد و کلید را خودش به Endpoint می‌فرستد؛ Agent و Sub-Agent فقط
  نتیجه مدل را می‌بینند و هیچ مسیری برای خواندن کلید ندارند.
- حذف Tool، Secretهای اختصاصی آن را با تأیید کاربر از Keychain پاک می‌کند.

## ۷. MCP و مجوزها

- MCP Tool به Capability نگاشت می‌شود و همان Policy و Grant را می‌گیرد؛ Annotation
  در MCP هرگز ورودی تصمیم امنیتی نیست و پیش‌فرض Provider نامطمئن
  `destructive + external + non_idempotent` است.
- Sampling پیش‌فرض `deny` است و در صورت فعال‌سازی از مسیر قابلیت `llm.*` با همان
  Routing، Privacy Class و سقف بودجه می‌گذرد، نه از مسیر جدا؛ Sampling دارای Tool در MVP ممنوع و `includeContext`
  غیر از `none` رد می‌شود. فعال‌سازی آن Policy صریح، سقف تعداد و هزینه روزانه و
  نمایش مدل مقصد می‌خواهد و هر Tool Call حاصل از آن دوباره از Policy می‌گذرد.
- Elicitation معادل Approval نیست و جدا نمایش داده می‌شود؛ Form Mode رمز و Token و
  کد یک‌بارمصرف نمی‌خواهد و URL Mode دامنه کامل را نشان می‌دهد و رضایت صریح می‌خواهد.
- Resource شناسه Capability یکتا و Allowlist دقیق URI دارد و Policy آن بر اساس الگوی
  URI اعمال می‌شود، نه یک `resource.read` عمومی.
- فرمان MCP Server هنگام ثبت، کد دلخواه است: Handshake کشف در Sandbox محدود، بدون
  Secret و بدون شبکه انجام می‌شود و فرمان نیازمند تأیید صریح کاربر است.

## ۸. مدل‌ها به‌عنوان قابلیت (`llm.*`)

- مدل‌ها Capability هستند: `llm.chat`، `llm.embed`، `llm.vision` و
  `llm.transcribe`، با چند Provider (API سازگار با OpenAI، Ollama و مدل محلی و
  دیگران). هر Agent یا به یک مدل مشخص Binding دارد یا `llm.*` صدا می‌زند.
- Routing بر اساس ویژگی اعلام‌شده Provider و مدل (Context، Modality، هزینه،
  تأخیر، Locality و Privacy Class) قطعی است و تصمیم Routing با Provider مقصد در
  ژورنال ثبت می‌شود؛ تغییر مقصد در Retry یعنی ثبت و، برای داده حساس، تأیید تازه.
- Pinning فقط‌محلی (Local-Only) برای Agent یا داده حساس یعنی Routing فقط به
  Provider محلی مجاز است؛ نبود آن خطای `model_unavailable` می‌دهد و سقوط بی‌صدا
  به Provider ابری ممنوع است.
- مصرف Token و هزینه هر فراخوانی `llm.*` به ازای زنجیره Principal حساب می‌شود و
  از بودجه همان Agent و والدهایش کم می‌شود؛ رسیدن به سقف `budget_exceeded` است.
- خروجی مدل داده نامطمئن است، نه دستور؛ Tool Call پیشنهادی مدل دوباره از Policy می‌گذرد.

## ۹. Built-inها

In-Process فقط برای Allowlist محدود تبدیل داده خالص است؛ Scheduler و Policy کامپوننت Runtime‌اند، نه Built-in Tool.
معیار Built-in شدن: بدون IO، بدون شبکه، قطعی، بدون وابستگی سنگین و کد کوچک و
قابل بازبینی. هر Built-in جدید ADR می‌خواهد. همه‌چیز دیگر Out-of-Process یا MCP است
و Plugin شخص ثالث In-Process وجود ندارد، چون Rust ABI پایدار ندارد.

## ۱۰. Audit تصمیم‌ها

هر تصمیم Policy (allow/ask/deny)، هر Approval و هر رد، با صدا زننده، Capability،
Provider، دلیل تصمیم و `correlation_id` در ژورنال Append-only ثبت می‌شود؛ زنجیره
کامل Principal، هر Delegation با Sub-Budget و مصرف آن، تعیین و حذف Agent اصلی و
تصمیم Routing مدل با Provider مقصد هم ثبت می‌شود.
کاربر می‌تواند با CLI تاریخچه را ببیند و Grantهای فعال را فهرست و لغو کند.

## ۱۱. معیار پذیرش

1. Tool بدون Grant شبکه روی Windows با AppContainer و Linux با Landlock و Namespace
   نتواند اتصال خروجی بسازد؛ روی macOS نبود محصورسازی مسیر صریح برچسب بخورد و ادعای
   معادل آن دو سیستم‌عامل نشود.
2. تلاش برای خواندن بیرون از مسیر Grant، شامل Symlink و Junction و ADS و نام کوتاه، در Sandbox رد و ثبت شود.
3. ماتریس پیش‌فرض Policy با تست جدول‌محور برای همه ترکیب‌های side_effect و صدا زننده پوشش داده شود.
4. `ask` بدون پاسخ کاربر پس از ۱۲۰ ثانیه رد شود و اجرا اتفاق نیفتد.
5. کشتن Tool هیچ Process فرزندی به جا نگذارد.
6. Secret در Log و Audit و خروجی خطا دیده نشود؛ کلید Provider مدل در هیچ Context و Prompt و خروجی `llm.*` ظاهر نشود.
7. Sub-Agent نتواند بیرون از اشتراک Grant والد و Manifest خودش اجرا کند و مجموع
   مصرف فرزندان از بودجه والد بیشتر نشود؛ عمق بیش از ۳ و چرخه Delegation رد شود.
8. Agent اصلی نتواند Policy را عوض کند، Agent اصلی تعیین کند، Workflow ثبت کند یا
   عمل خودش را تأیید کند؛ تعیین Agent اصلی بدون احراز مجدد سیستم‌عامل رد شود.
9. Process Agent خارجی همان Sandbox و Grant Tool را بگیرد و Agent با Pinning
   فقط‌محلی به Provider ابری نرود.

## اسناد مرتبط

- [مدل تهدید](threat-model.md)
- [زنجیره تأمین و امضا](supply-chain.md)
- [Remote و دستگاه‌ها](remote-and-devices.md)
- [UI و CLI](../07-product/ui-and-cli.md)
