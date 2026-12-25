# Veytron — Architecture Vision & Implementation Specification

**عنوان:** سند مرجع چشم‌انداز، معماری کلان و نقشه پیاده‌سازی Veytron  
**نسخه سند:** 2.0  
**وضعیت:** Proposed Baseline — مرجع طراحی برای توسعه نسخه‌های بعدی
**تغییرات نسخه ۲٫۰:** نام پروژه از Gulag به Veytron تغییر کرد؛ زبان Runtime Core از Go به Rust تغییر کرد؛ بخش‌های ۱۰، ۱۵٫۳، ۳۴٫۱، ۳۹، ۴۱، ۴۶، ۵۱ و ۵۲ بازنویسی شدند و مدل هم‌زمانی Rust به سند اضافه شد. معماری، مدل مفهومی و Invariantها بدون تغییر ماندند. هیچ کدی هنوز وجود ندارد؛ پروژه در مرحله طراحی و ایده‌پردازی است.  
**زبان سند:** فارسی؛ نام APIها، نوع‌ها و قراردادهای فنی به انگلیسی  
**مخاطب:** معمار سیستم، توسعه‌دهندگان Core، توسعه‌دهندگان Tool، Agent و Workflow

---

## 0. هدف و نحوه استفاده از این سند

این سند مشخص می‌کند Veytron قرار است چه محصولی باشد، از چه اجزایی تشکیل شود، این اجزا چگونه با هم تعامل کنند و پیاده‌سازی آن با چه اصولی پیش برود.

این سند فقط معرفی محصول نیست؛ مبنای تصمیم‌های معماری و پیاده‌سازی است. هر تغییر مهم در Runtime، Tool Contract، Protocol، Workflow Engine یا Agent Engine باید با اصول این سند سازگار باشد یا از طریق یک Architecture Decision Record (ADR) دلیل تغییر را ثبت کند.

### اولویت تصمیم‌ها

در صورت تعارض میان اسناد یا کدها، ترتیب زیر ملاک است:

1. اصول و Invariantهای معماری این سند؛
2. ADRهای پذیرفته‌شده و نسخه‌بندی‌شده؛
3. قراردادهای عمومی SDK و Protocol؛
4. مستندات هر Package؛
5. پیاده‌سازی فعلی.

وجود یک Package، Interface یا فایل به‌تنهایی به معنای پیاده‌سازی کامل آن قابلیت نیست. قابلیت زمانی «پیاده‌سازی‌شده» محسوب می‌شود که رفتار واقعی، خطاها، چرخه عمر و تست‌های مرتبط را داشته باشد.

---

# بخش اول — هویت و چشم‌انداز محصول

## 1. Veytron چیست؟

**Veytron یک Local-First, Dynamic, Extensible Runtime برای ساخت و اجرای دستیارهای هوشمند شخصی است.**

Veytron صرفاً یک Chatbot، یک LLM Wrapper، یک Coding Agent یا یک Desktop Application نیست. Veytron محیط اجرایی مرکزی‌ای است که قابلیت‌های مستقل را کشف، ثبت، اجرا، ترکیب، پایش و مدیریت می‌کند.

محصول نهایی برای کاربر شبیه یک دستیار کامل و پیوسته، شبیه Jarvis، رفتار می‌کند؛ اما از نظر معماری یک سیستم واحد و یکپارچه نیست. این دستیار از تعداد زیادی جزء مستقل تشکیل می‌شود:

- ابزارهای سیستم‌عامل؛
- ابزارهای توسعه نرم‌افزار؛
- مدل‌های هوش مصنوعی؛
- الگوریتم‌های تخصصی؛
- Agentهای مبتنی بر LLM؛
- Workflowها و Automationها؛
- اتصال‌دهنده‌های سرویس‌های خارجی و داخلی؛
- سیستم Context، Memory و Knowledge؛
- رابط‌های کاربری متعدد.

تمام این اجزا از طریق قراردادهای پایدار با Runtime همکاری می‌کنند.

### تعریف رسمی

> **Veytron is a local-first, dynamic runtime for personal intelligent systems. It discovers, executes, and composes independent capabilities—through a unified Tool contract—so that tools, agents, workflows, models, and integrations can cooperate without being tightly coupled to one another or to a specific AI model, programming language, UI, or transport.**

### محصول اولیه

اولین Persona اصلی Veytron، **Developer Assistant** است. بنابراین قابلیت‌های اولیه روی شناخت محیط توسعه‌دهنده، پروژه‌ها، کد، IDE، مرورگر، سیستم‌عامل، برنامه‌ریزی کار، امنیت ایستگاه کاری و اتوماسیون کارهای توسعه متمرکز می‌شوند.

با این حال، Runtime نباید به Developer Assistant محدود شود. توسعه‌دهنده باید بتواند بعدها ابزارها و Workflowهای شخصی دیگری نیز به آن اضافه کند، بدون اینکه هسته برای هر قابلیت جدید بازنویسی شود.

---

## 2. مسئله‌ای که Veytron حل می‌کند

دستیارهای متداول معمولاً این الگو را دارند:

```text
User → Chat UI → LLM → Tools → Response
```

این مدل برای پاسخ به درخواست‌های مقطعی مناسب است، اما برای دستیار دائمی‌ای که باید محیط کاربر را مشاهده کند، در پس‌زمینه فعالیت داشته باشد، رویدادها را دنبال کند، برنامه‌های چندمرحله‌ای اجرا کند و حتی بدون LLM به کار ادامه دهد، کافی نیست.

Veytron الگوی دیگری دارد:

```text
                 VEYTRON RUNTIME
                       │
        ┌──────────────┼──────────────┐
        │              │              │
      Tools          Agents        Workflows
        │              │              │
        └──────────────┼──────────────┘
                       │
              Capabilities & Events
                       │
              Context / Knowledge
                       │
             User-facing Assistant
```

Runtime همواره فعال و مستقل از LLM است. مدل زبانی فقط وقتی برای فهم زبان طبیعی، استدلال، برنامه‌ریزی یا تصمیم‌گیری لازم باشد وارد جریان می‌شود.

---

## 3. اصول بنیادی محصول

### 3.1 Local-First

بخش اصلی اجرا روی دستگاه کاربر انجام می‌شود. قطع اینترنت، خاموش بودن Server یا در دسترس نبودن LLM نباید قابلیت‌های محلی و قطعی را از کار بیندازد.

### 3.2 Runtime-First

ارزش اصلی Veytron در Runtime و قراردادهای آن است، نه در یک Tool، یک Agent یا یک مدل خاص. Runtime باید پایدار بماند و قابلیت‌ها به آن اضافه شوند.

### 3.3 Tool-Centric

واحد بنیادی قابل کشف و اجرا در Veytron مفهوم `Tool` است. Agent و Workflow نیز از دید Runtime، Tool هستند و باید از مسیر عمومی اجرا استفاده کنند.

### 3.4 Capability-Based Composition

هیچ Tool نباید به پیاده‌سازی مشخص Tool دیگری وابسته باشد. وابستگی‌ها با Capability بیان می‌شوند و Runtime Provider مناسب را پیدا می‌کند.

### 3.5 Event-Driven Cooperation

اجزای مستقل با Eventها از اتفاقات مطلع می‌شوند. ارتباط مستقیم و وابستگی سخت میان اجزا ممنوع است، مگر درون implementation خصوصی یک Tool.

### 3.6 LLM-Optional

LLM یک قابلیت اختیاری است. Safe Lock، Activity Tracking، Scheduler و Workflowهای قطعی باید بدون LLM کار کنند.

### 3.7 Language-Agnostic Tool Ecosystem

Runtime نباید فرض کند همه Toolها با Rust نوشته شده‌اند. Rust، Go، Python و زبان‌های دیگر می‌توانند Tool ارائه دهند، به شرط رعایت قرارداد ارتباطی.

### 3.8 UI Independence

Runtime نباید به Slint یا هیچ UI دیگری وابسته باشد. چند UI باید بتوانند هم‌زمان به یک Runtime متصل شوند.

### 3.9 Failure Isolation

خرابی یک Tool یا Agent نباید کل Runtime یا Toolهای مستقل دیگر را از کار بیندازد.

### 3.10 Incremental Extensibility

افزودن قابلیت جدید باید تا حد ممکن صرفاً با نصب یا ثبت Tool جدید انجام شود. تغییر Core فقط وقتی لازم است که خود قرارداد عمومی Runtime به قابلیت جدیدی نیاز داشته باشد، نه برای هر محصول یا Tool جدید.

> «بی‌نهایت» در این سند به معنی توسعه‌پذیری بدون سقف ثابت و بدون نیاز به بازطراحی برای هر قابلیت جدید است؛ نه اینکه هیچ‌وقت Protocol یا Runtime نیاز به نسخه جدید پیدا نکند.

---

# بخش دوم — مرزبندی سیستم

## 4. دو بخش اصلی: Client و Server

Veytron از دو محیط اصلی تشکیل می‌شود: **Client** و **Server**.

### 4.1 Client

Client محیط اصلی اجرا و محل وقوع بیشتر اتفاقات است. Client شامل موارد زیر است:

- Veytron Runtime؛
- Toolها و Providerهای محلی؛
- Agentها و Workflowها؛
- مدل‌های محلی و اتصال به مدل‌های ابری؛
- Context و Knowledge محلی؛
- ذخیره‌سازی محلی؛
- رابط‌های کاربری؛
- اتصال به سیستم‌عامل، دوربین، میکروفون، IDE، مرورگر و سرویس‌ها.

Client باید بدون اتصال به Server هم به کار خود ادامه دهد.

### 4.2 Server

Server جایگزین Client نیست و مغز اصلی Veytron محسوب نمی‌شود. Server فقط قابلیت‌هایی را ارائه می‌دهد که ذاتاً به ارتباط بین دستگاه‌ها یا نگهداری داده خارج از دستگاه نیاز دارند:

- Remote Connectivity / Relay؛
- اتصال امن چند دستگاه؛
- Sync داده‌هایی که کاربر انتخاب کرده است؛
- Backup اختیاری؛
- نگهداری اطلاعات حساب و دستگاه در صورت نیاز محصول؛
- Push Notification یا تحویل پیام Remote؛
- Gateway برای اتصال Remote Client به Runtime دستگاه کاربر.

Server نباید برای اجرای Tool محلی، پردازش Vision، Activity Tracking یا اجرای Workflowهای محلی الزامی باشد.

### 4.3 قانون وابستگی Client به Server

```text
Client ───────► Server     ارتباط خروجی امن و اختیاری
  │
  └───────────► Local execution continues without Server
```

در صورت قطع Server:

- Toolهای محلی فعال می‌مانند؛
- Event Bus محلی کار می‌کند؛
- Workflowهای محلی ادامه می‌یابند؛
- داده‌های محلی نگهداری می‌شوند؛
- عملیات Sync در صف انتظار قرار می‌گیرد و بعداً قابل ادامه است.

---

# بخش سوم — مدل مفهومی مرکزی

## 5. موجودیت‌های اصلی

### 5.1 Runtime

محیط اجرایی مرکزی Veytron است. مسئول کشف، ثبت، حل Dependency، انتخاب Provider، مدیریت Lifecycle، اجرای درخواست‌ها، Route کردن Eventها و ارائه API به Clientهاست.

Runtime نباید منطق اختصاصی Vision، Notion، Git، Safe Lock یا هیچ قابلیت محصولی را در خود داشته باشد.

### 5.2 Tool

Tool یک واحد قابل معرفی، کشف، اجرا و ترکیب است. از بیرون دارای یک Manifest/Descriptor و یک یا چند Capability است.

نمونه‌ها:

- `system.screen_lock`
- `filesystem.read`
- `activity.vscode`
- `vision.face_identity`
- `external.notion.write`
- `model.whisper.transcribe`

یک Tool می‌تواند Long-lived یا Invocation-oriented باشد.

### 5.3 Agent

Agent از دید Runtime یک Tool است. تفاوتش در implementation داخلی آن است: معمولاً از یک یا چند مدل، Context، Tool Catalog، حافظه و چرخه Reasoning استفاده می‌کند.

Agent نباید Registry یا Process Host را مستقیماً بشناسد. ابزارهای قابل استفاده را از Runtime Catalog می‌گیرد و اجرای آن‌ها را از Runtime درخواست می‌کند.

### 5.4 Workflow

Workflow نیز یک Tool است؛ با این تفاوت که implementation آن یک Graph از Nodeها و Edgeهاست. Nodeها می‌توانند Capability را اجرا کنند، منتظر Event بمانند، شرط بررسی کنند، زمان‌بندی شوند یا شاخه‌های موازی بسازند.

Workflow می‌تواند Tool، Agent یا Workflow دیگری را از طریق قرارداد عمومی Runtime فراخوانی کند.

### 5.5 Capability

Capability قرارداد رفتاری‌ای است که یک Tool ارائه می‌دهد و Tool دیگر می‌تواند به آن وابسته باشد.

مثال:

```text
Capability: vision.face_identity
Provider:    face-recognition-onnx
Consumer:    safe-lock-workflow
```

Consumer فقط Capability را می‌شناسد؛ نه Provider را.

Capability نباید فقط یک نام مبهم باشد. برای Capabilityهای قابل فراخوانی باید حداقل این موارد در قرارداد مشخص باشند:

- شناسه پایدار؛
- نسخه قرارداد؛
- توضیح رفتار و semantics؛
- Input Schema؛
- Output Schema؛
- خطاهای قابل انتظار؛
- ویژگی‌های اجرایی مهم، در صورت نیاز.

### 5.6 Provider

Provider پیاده‌سازی اجرایی یک Tool است. Registry آن را اجرا نمی‌کند و فقط Metadata را نگه می‌دارد.

Provider می‌تواند:

- یک Rust component درون Process Runtime باشد (فقط Built-in)؛
- یک Binary مستقل Rust باشد؛
- یک Process مستقل Go باشد؛
- یک MCP Server موجود باشد که از طریق آداپتور MCP وصل شده است؛
- یک Process پایتون باشد؛
- در آینده یک WASM module یا Remote endpoint باشد.

### 5.7 Tool Host

Tool Host اجرای Provider را در محیط مناسب مدیریت می‌کند. نمونه‌ها:

- `InProcessHost`؛
- `ProcessHost`؛
- Hostهای آینده.

Host مسئول Start، Stop، اتصال Protocol، Health و مدیریت خرابی است.

### 5.8 Model

مدل نیز از منظر استفاده عملیاتی باید از طریق قرارداد Tool/Capability قابل دسترسی باشد. مدل LLM، مدل Vision، مدل Speech و Embedding می‌توانند Providerهای Capabilityهای متفاوت باشند.

مدل سنگین الزاماً در Core بارگذاری نمی‌شود؛ ممکن است در Process مستقل اجرا شود.

### 5.9 UI Client

UI یک Client برای Runtime است، نه Tool و نه بخشی از Core. UI می‌تواند درخواست اجرا بدهد، Catalog را بخواند، وضعیت را مشاهده کند و Event دریافت کند.

---

## 6. تفاوت Tool، Capability، Provider و Manifest

این چهار مفهوم نباید با هم اشتباه شوند:

| مفهوم | پرسشی که پاسخ می‌دهد | مثال |
|---|---|---|
| Tool | چه واحد قابل نصب/اجرا/ترکیبی داریم؟ | `face-recognition` |
| Capability | چه کاری با چه قراردادی قابل انجام است؟ | `vision.face_identity` |
| Provider | چه پیاده‌سازی‌ای آن کار را انجام می‌دهد؟ | ONNX Runtime provider |
| Manifest | این Tool چگونه خودش را معرفی می‌کند؟ | `manifest.json` |

رابطه:

```mermaid
flowchart TB
    M[Tool Manifest] --> D[Validated Tool Descriptor]
    D --> R[Registry]
    D --> C[Capabilities Provided / Required]
    R --> RS[Provider Selection]
    RS --> P[Provider]
    P --> H[Tool Host]
    H --> I[Tool Instance or Process]
```

Registry باید Descriptor را ذخیره کند، نه Object اجرایی را.

---

# بخش چهارم — معماری کلان Client

## 7. دیاگرام معماری سطح بالا

```mermaid
flowchart TB
    subgraph CLIENT["Veytron Client — User Device"]
        subgraph INTERFACES["Interfaces / Clients"]
            SLINT["Desktop UI — Slint"]
            CLI["CLI"]
            WEB["Local Web UI — Future"]
            MOBILE["Mobile / Remote Client — Future"]
            IDE["IDE Extension — Future"]
        end

        subgraph CORE["Veytron Runtime Core — Rust"]
            API["Runtime API / Facade"]
            DISC["Discovery"]
            REG["Tool Registry"]
            CAP["Capability Registry"]
            RES["Dependency Resolver + Provider Selector"]
            PM["Provider / Host Manager"]
            EXEC["Execution Engine"]
            LIFE["Lifecycle Manager"]
            HEALTH["Health Monitor"]
            BUS["Event Bus"]
            MSG["Messaging / Transport Abstraction"]
            SCHED["Scheduler"]
            CATALOG["Tool Catalog Read Model"]
            CTX["Context Engine"]
            CONFIG["Configuration"]
            STATE["Runtime State"]
        end

        subgraph ECOSYSTEM["Tool Ecosystem"]
            SIMPLE["System / Developer / Connector Tools"]
            MODELS["Model Tools: LLM / Vision / Speech / Embedding"]
            AGENTS["Agent Tools"]
            FLOWS["Workflow Tools"]
        end

        subgraph DATA["Local Data"]
            OPDB["Operational Metadata Store"]
            ANALYTICS["DuckDB — Activity / Analytics"]
            FILES["Files / Models / Media Assets"]
            KNOWLEDGE["Knowledge Graph + Memory Store"]
        end
    end

    SLINT --> API
    CLI --> API
    WEB --> API
    IDE --> API
    MOBILE --> API

    API --> CATALOG
    API --> EXEC
    API --> BUS
    API --> STATE

    DISC --> REG
    REG --> CAP
    CAP --> RES
    RES --> PM
    PM --> LIFE
    PM --> HEALTH
    EXEC --> PM
    EXEC --> BUS
    SCHED --> EXEC
    BUS --> CTX
    CTX --> KNOWLEDGE
    CONFIG --> OPDB
    STATE --> OPDB
    BUS --> ANALYTICS

    EXEC --> SIMPLE
    EXEC --> MODELS
    EXEC --> AGENTS
    EXEC --> FLOWS

    SIMPLE --> BUS
    MODELS --> BUS
    AGENTS --> EXEC
    FLOWS --> EXEC
```

این دیاگرام نقش‌ها را نشان می‌دهد، نه الزاماً تعداد Processها. بعضی Packageها در یک Process هستند و بعضی Toolها در Process مستقل اجرا می‌شوند.

## 8. Runtime Core: مسئولیت‌ها

Core از Subsystemهای مستقل تشکیل می‌شود:

| Subsystem | مسئولیت اصلی | خارج از مسئولیت آن |
|---|---|---|
| Runtime | هماهنگی و چرخه عمر کل سیستم | منطق اختصاصی Tool |
| Discovery | پیدا کردن Manifestها و اعتبارسنجی اولیه | اجرای منطق Tool |
| Registry | نگهداری Descriptor و Indexها | اجرای Tool و Start کردن Process |
| Capability Registry | نگهداری قراردادها و Providerها | انتخاب بدون Policy یا اجرای مستقیم |
| Resolver | ساخت Dependency Plan | اجرای نودها |
| Provider Selector | انتخاب Provider سازگار | پیاده‌سازی Capability |
| Provider Manager | مدیریت Provider و Hostها | منطق تجاری Tool |
| Executor | اجرای Invocation و مدیریت Request | نگهداری Metadata اصلی |
| Lifecycle | وضعیت Start/Stop و انتقال‌های مجاز | تصمیم‌گیری درباره Business Logic |
| Health | سلامت و Heartbeat | جایگزینی Lifecycle |
| Event Bus | توزیع Event | ذخیره‌سازی اجباری تمام Eventها |
| Messaging | انتقال پیام بین مرزهای اجرا | API عمومی Tool |
| Scheduler | اجرای زمان‌بندی‌شده یا تأخیری | منطق Workflow |
| Catalog | نمای خواندنی برای Agent/UI | دسترسی مستقیم به Registry داخلی |
| Context Engine | ساخت Context مرتبط با درخواست | اجرای Tool |
| Configuration | تنظیمات پایدار | وضعیت لحظه‌ای Runtime |
| State | وضعیت موقت Runtime | حافظه بلندمدت کاربر |

### 8.1 Runtime نباید God Object شود

Runtime می‌تواند مالک Subsystemها باشد، اما نباید تمام منطق آن‌ها را داخل یک Struct یا Package واحد پیاده کند.

الگوی مطلوب:

```text
Runtime Facade
  ├── delegates to Discovery
  ├── delegates to Registry/Resolver
  ├── delegates to Provider Manager
  ├── delegates to Executor
  ├── delegates to Lifecycle/Health
  ├── delegates to Event Bus
  └── delegates to Scheduler/Context
```

API عمومی باید عملیات سطح Runtime را ارائه کند؛ نه Getterهایی برای بیرون دادن Pointerهای داخلی مثل Registry، Executor یا Event Bus.

### 8.2 مدل هم‌زمانی Core

Core با Rust و Tokio پیاده می‌شود. قواعد هم‌زمانی:

- هر واحد کار هم‌زمان یک Tokio task است؛ ساخت task بدون مالک و بدون مسیر Shutdown ممنوع است.
- ارتباط بین Subsystemها با `tokio::sync::mpsc` (Command)، `broadcast` (Event) و `watch` (وضعیت) انجام می‌شود.
- Cancellation با `CancellationToken` منتشر می‌شود و هر عملیات طولانی باید آن را واقعاً رعایت کند.
- زیرسیستم‌های حالت‌مند با ترتیب رویداد مهم (Provider Manager و Lifecycle) الگوی Actor دارند: یک task مالک State است و بقیه با پیام با آن حرف می‌زنند.
- Registry خواندن‌محور است و پشت `RwLock` قرار می‌گیرد؛ Snapshot خواندنی برای Catalog ساخته می‌شود.
- دامنه خالص (`veytron-core`) sync و بدون IO است؛ async فقط در لبه‌هاست: Host، Messaging، Agent و Runtime API.
- هیچ Lockای نباید در طول `await` نگه داشته شود.
- Shutdown باید ساخت‌یافته باشد: توقف پذیرش کار جدید، Cancel یا Drain با Policy، سپس Join شدن taskها با Timeout.

---

# بخش پنجم — قرارداد Tool و معماری Plugin

## 9. Tool Contract

هر Tool باید یک قرارداد نسخه‌بندی‌شده داشته باشد. قرارداد دو شکل دارد:

1. **Manifest** برای معرفی و Discovery؛
2. **Execution Protocol / SDK** برای تعامل زمان اجرا.

Manifest نباید شامل منطق اجرایی باشد. فقط مشخصات لازم برای فهمیدن، اعتبارسنجی، ثبت و راه‌اندازی Tool را بیان می‌کند.

### 9.1 نمونه Manifest پیشنهادی

```json
{
  "manifest_version": "1.0",
  "id": "vision.face-identity",
  "name": "Face Identity",
  "version": "1.2.0",
  "description": "Identifies a face from an image or frame reference.",
  "classification": ["vision", "identity"],
  "implementation": {
    "kind": "process",
    "protocol": "veytron-tool/1",
    "entrypoint": "bin/face-identity",
    "args": [],
    "working_directory": "."
  },
  "provides": [
    {
      "id": "vision.face_identity",
      "version": "1.0.0",
      "input_schema": "schemas/face-identity-input.json",
      "output_schema": "schemas/face-identity-output.json"
    }
  ],
  "requires": [
    {
      "capability": "vision.face_detection",
      "version": ">=1.0.0"
    }
  ],
  "optional_requires": [],
  "events": {
    "publishes": ["vision.face.identified"],
    "subscribes": []
  },
  "configuration_schema": "schemas/config.json",
  "metadata": {
    "vendor": "community",
    "category": "vision"
  }
}
```

این نمونه قرارداد پیشنهادی است؛ پیاده‌سازی باید آن را با اعتبارسنجی نسخه، مسیرها و فیلدهای اجباری enforce کند.

### 9.2 فیلدهای اصلی Manifest

- `manifest_version`: نسخه ساختار Manifest؛
- `id`: شناسه پایدار و یکتا؛
- `name`, `description`: اطلاعات نمایش؛
- `version`: نسخه خود Tool؛
- `classification`: دسته‌بندی آزاد برای جست‌وجو و نمایش؛
- `implementation`: نوع Host و اطلاعات اجرای آن؛
- `provides`: Capabilityهایی که Tool ارائه می‌دهد؛
- `requires`: نیازمندی‌های اجباری؛
- `optional_requires`: قابلیت‌های اختیاری؛
- `events`: Eventهای قابل انتشار و مصرف؛
- `configuration_schema`: قرارداد تنظیمات؛
- `metadata`: اطلاعات توسعه‌پذیر.

### 9.3 Tool Type نباید مسیر اجرای Core را تعیین کند

`Tool`, `Agent`, `Workflow` می‌توانند به‌عنوان Classification یا Metadata ثبت شوند؛ اما Core نباید برای اجرای آن‌ها `switch` اختصاصی داشته باشد.

اجرای همه آن‌ها از یک قرارداد عمومی انجام می‌شود. تفاوتشان در Provider/Implementation است:

- Native Tool با InProcess Provider؛
- External Tool با Process Provider؛
- Agent با Agent implementation/provider؛
- Workflow با Workflow implementation/provider.

Core تنها بر اساس قرارداد اجرایی و Host سازگار تصمیم می‌گیرد؛ نه بر اساس نام محصول یا منطق داخلی آن.

---

## 10. In-Process و Out-of-Process

### 10.1 In-Process — فقط Built-in

Rust ABI پایدار ندارد؛ بنابراین Plugin شخص ثالث In-Process در Veytron وجود ندارد.
In-Process فقط برای قابلیت‌های Built-in است که همراه Core کامپایل می‌شوند:
تبدیل ساده داده، ابزار محاسباتی کوچک یا بعضی ابزارهای داخلی Rust.

مزایا:

- سربار کمتر؛
- ارتباط مستقیم و سریع؛
- مصرف منابع کمتر.

محدودیت‌ها:

- Panic یا Memory Leak می‌تواند Runtime را تحت تأثیر قرار دهد؛
- ایزوله‌سازی واقعی وجود ندارد؛
- افزودن ابزار In-Process جدید نیازمند Build جدید Core است.

در نتیجه In-Process باید انتخاب محدود و آگاهانه باشد و مسیر توسعه‌پذیری عمومی پروژه نیست.

### 10.2 Out-of-Process — مسیر اصلی توسعه‌پذیری

برای مدل‌های سنگین، کدهای چندزبانه، کارهای طولانی‌مدت، وابستگی‌های حجیم،
Toolهای شخص ثالث و اجزایی که باید مستقل Crash/Restart شوند.

نمونه:

- Vision با Rust یا Python؛
- Whisper با Python یا Binary مستقل؛
- LLM Server محلی؛
- Activity Tracker؛
- Browser Integration؛
- Connector شبکه‌ای؛
- MCP Serverهای موجود، از طریق آداپتور MCP.

مزایا:

- Failure Isolation؛
- امکان استفاده از زبان‌های مختلف؛
- مدیریت مستقل منابع و نسخه‌ها؛
- Restart بدون Restart کردن Runtime.

در آینده WASM (Component Model) می‌تواند Host سوم باشد؛ تا آن زمان هیچ قراردادی
نباید فرض کند Plugin بومی شخص ثالث وجود دارد.

### 10.3 یک قرارداد، چند Host

```mermaid
flowchart TB
    D[Tool Descriptor] --> PM[Provider / Host Manager]
    PM --> SEL{Execution Host}
    SEL --> IN[In-Process Host — Built-in only]
    SEL --> OUT[Process Host]
    SEL --> MCP[MCP Adapter Host]
    SEL --> FUTURE[Future Host: WASM / Remote]
    IN --> T1[Rust Built-in Component]
    OUT --> T2[Rust / Go / Python / C++ Process]
    MCP --> T3[Existing MCP Server]
```

Consumer نباید بداند Provider در کدام Process یا با چه زبانی اجرا می‌شود.

## 11. چرخه کشف و نصب Tool

Discovery و Execution دو مرحله مستقل هستند.

### 11.1 Discovery

```text
Tool Directories / Installed Packages
          ↓
Manifest Scanner
          ↓
Manifest Parser
          ↓
Manifest Validator
          ↓
Canonical Descriptor
          ↓
Registry
          ↓
Dependency Resolver
```

Discovery نباید برای خواندن Manifest، Process Tool را اجرا کند.

### 11.2 Activation

```text
Descriptor
   ↓
Provider Selection
   ↓
Provider Manager
   ↓
Host Creation
   ↓
Process/Instance Start
   ↓
Handshake + Protocol Validation
   ↓
Initialize
   ↓
Ready
```

### 11.3 نصب و حذف

در نسخه‌های آینده Package Manager می‌تواند Tool را در مسیرهای استاندارد نصب کند. Runtime فقط Packageهای نصب‌شده را Discover می‌کند. نصب/به‌روزرسانی باید Atomic باشد: نسخه ناقص نباید به‌عنوان نسخه فعال ثبت شود.

### 11.4 امنیت Manifest و Executable

Manifest به‌تنهایی نباید مجوز اجرای هر فایل دلخواهی را صادر کند. مسیر Executable باید نسبت به Package Root اعتبارسنجی شود؛ مسیرهای خارج از Package، Symlinkهای خطرناک و آرگومان‌های نامعتبر باید کنترل شوند. این موضوع به معنی ساخت RBAC یا Permission Framework نیست؛ حداقل ایمنی اجرای Process است.

---

# بخش ششم — Capability و Dependency

## 12. Capability Contract

Capability صرفاً یک Label برای Tool نیست؛ قرارداد یک رفتار است.

نمونه:

```text
vision.face_identity
```

باید مشخص باشد:

- ورودی تصویر، Frame Reference یا Stream Handle است؟
- خروجی شامل Identity، Confidence و وضعیت Unknown است؟
- Confidence در چه بازه و semantics قرار دارد؟
- در نبود چهره چه نتیجه‌ای برمی‌گردد؟
- نسخه قرارداد چیست؟

اگر دو Provider یک Capability را ارائه می‌دهند، باید از نظر قرارداد سازگار باشند.

### 12.1 Capability Versioning

نسخه Capability مستقل از نسخه Tool است.

- Tool version نشان می‌دهد implementation چه نسخه‌ای دارد.
- Protocol version نشان می‌دهد Tool و Runtime چگونه پیام ردوبدل می‌کنند.
- Capability version نشان می‌دهد قرارداد رفتاری چه نسخه‌ای دارد.

نسخه اولیه می‌تواند Semantic Versioning ساده داشته باشد. Resolver در ابتدا می‌تواند Exact یا Constraintهای محدود را پشتیبانی کند؛ اما مدل داده باید برای گسترش آماده باشد.

---

## 13. Dependency Resolution

Toolها وابستگی خود را با Capability اعلام می‌کنند، نه Tool ID.

مثال Safe Lock:

```text
Safe Lock Workflow
  requires:
    - vision.face_identity
    - system.screen_lock
```

Runtime Providerها را انتخاب می‌کند:

```mermaid
flowchart TB
    SAFE[Safe Lock] --> FACE[vision.face_identity]
    SAFE --> LOCK[system.screen_lock]
    FACE --> F1[InsightFace Provider]
    FACE --> F2[Lightweight ONNX Provider]
    LOCK --> L1[Linux Screen Lock Provider]
    LOCK --> L2[Windows Screen Lock Provider]
```

Safe Lock هیچ‌کدام از Providerهای بالا را نمی‌شناسد.

### 13.1 الزامات Resolver

- Required و Optional Dependency؛
- Dependency چندسطحی؛
- تشخیص Dependency مفقود؛
- تشخیص Cycle؛
- Provider compatibility؛
- ترتیب فعال‌سازی؛
- ترتیب توقف معکوس در صورت نیاز؛
- خروجی Plan قابل مشاهده و قابل Debug.

### 13.2 Provider Selection

اگر چند Provider برای یک Capability موجود باشند، انتخاب باید صریح، قابل توضیح و deterministic باشد.

ورودی‌های احتمالی:

1. سازگاری نسخه Capability؛
2. Platform و Architecture؛
3. وضعیت Health و Lifecycle؛
4. اولویت تنظیم‌شده؛
5. محدودیت منابع؛
6. نوع مدل/کیفیت/سرعت، اگر Capability آن را تعریف کند؛
7. انتخاب کاربر.

Resolver نباید با `providers[0]` یا ترتیب تصادفی Map تصمیم بگیرد.

اگر انتخاب Provider به امتیازدهی پیچیده نیاز دارد، این Policy باید در Provider Selector مستقل باشد.

---

# بخش هفتم — اجرای Tool و مدیریت چرخه عمر

## 14. دو چرخه مستقل: Lifecycle و Invocation

یکی از مهم‌ترین اصول Veytron این است که **Start/Stop Tool با Execute کردن Tool یکی نیست**.

### 14.1 Long-lived Tool

نمونه‌ها: Camera/Vision worker، Activity Tracker، Microphone Listener، Telegram Listener، Browser Monitor.

```text
Discover
  ↓
Load
  ↓
Start
  ↓
Initialize once
  ↓
Ready / Running
  ├── Execute Request #1
  ├── Execute Request #2
  ├── Publish Events
  ├── Health Heartbeat
  └── Receive Events
  ↓
Stop
  ↓
Shutdown once
```

### 14.2 Invocation-oriented Tool

نمونه‌ها: Calculator، Git Diff، File Metadata، Text Transformation.

```text
Ready Provider → Invoke → Result
```

Host می‌تواند Instance را برای چند Invocation نگه دارد یا برای Invocationهای خاص Process کوتاه‌عمر بسازد؛ این تصمیم باید در Manifest/Provider Policy قابل تعریف باشد.

### 14.3 Lifecycle States

وضعیت‌های پیشنهادی:

```text
Discovered
  → Validated
  → Loading
  → Starting
  → Ready
  → Running
  → Degraded
  → Failed
  → Stopping
  → Stopped
```

همه انتقال‌ها مجاز نیستند. Lifecycle Manager باید State Machine معتبر و تست‌شده داشته باشد.

### 14.4 Health با Lifecycle متفاوت است

- Lifecycle می‌گوید Tool در چه مرحله اجرایی است.
- Health می‌گوید Tool از نظر پاسخ‌گویی و کیفیت سرویس سالم است یا نه.

Health states:

- `unknown`؛
- `healthy`؛
- `degraded`؛
- `unhealthy`.

Tool ممکن است `Running` ولی `Unhealthy` باشد. همچنین Tool ممکن است `Ready` باشد اما هنوز هیچ Invocationی دریافت نکرده باشد.

---

## 15. Execution Engine

Execution Engine مسئول اجرای Invocation است؛ نه Discovery و نه نگهداری اصلی Descriptor.

درخواست اجرا باید حداقل شامل موارد زیر باشد:

- Request ID؛
- Tool ID یا Capability ID؛
- Input؛
- Context؛
- Deadline/Timeout؛
- Cancellation؛
- Correlation ID؛
- Causation ID؛
- Session/Workflow/Agent ID در صورت وجود؛
- Metadata قابل توسعه.

پاسخ اجرا باید شامل:

- Request ID؛
- Output ساختاریافته؛
- وضعیت موفقیت؛
- Error استاندارد در صورت شکست؛
- مدت زمان اجرا؛
- Metadata و Trace Information.

### 15.1 اجرای Capability

مسیر عمومی:

```text
Caller
  ↓
Runtime API
  ↓
Resolver / Provider Selector
  ↓
Selected Provider
  ↓
Executor
  ↓
Host
  ↓
Tool
  ↓
Structured Result
```

### 15.2 Cancellation و Timeout

تمام عملیات طولانی باید Context و Cancellation واقعی داشته باشند. Timeout نباید صرفاً با برگرداندن زودهنگام تابع شبیه‌سازی شود؛ Host باید بتواند درخواست را Cancel کند و اگر Process متوقف نشد، سیاست Termination اجرا شود.

### 15.3 Panic Isolation

Panic در Built-in Tool باید در مرز اجرا با `catch_unwind` گرفته و به خطای ساختاریافته تبدیل شود. این کار فقط با `panic = "unwind"` ممکن است و Lockهای poisoned باید مدیریت شوند. این کار جایگزین Process Isolation نیست؛ Toolهای پرریسک یا سنگین باید Out-of-Process باشند.

---

# بخش هشتم — Process Host و Protocol

## 16. Tool Host

Process Host اجرای Toolهای مستقل را مدیریت می‌کند:

- Spawn Process؛
- تنظیم Working Directory، Args و Environment؛
- اتصال IPC؛
- Handshake؛
- دریافت و Validate کردن Manifest/Descriptor؛
- Initialize و Start؛
- Execute؛
- دریافت Event؛
- Health/Heartbeat؛
- Shutdown Graceful؛
- Forced Termination؛
- تشخیص Crash و Exit Code؛
- Restart Policy با Backoff محدود؛
- Capture کردن stdout/stderr برای Logs.

Runtime نباید به زبان Process وابسته باشد.

## 17. Tool Protocol

برای Toolهای Out-of-Process یک Protocol نسخه‌بندی‌شده لازم است.

پیام‌های حداقلی:

- `hello` / `handshake`؛
- `describe`؛
- `initialize`؛
- `start`؛
- `execute`؛
- `execute_result`؛
- `event_publish`؛
- `event_delivery`؛
- `health` / `heartbeat`؛
- `shutdown`؛
- `error`.

Envelope عمومی:

```json
{
  "protocol_version": "1",
  "message_type": "execute",
  "request_id": "req-...",
  "correlation_id": "corr-...",
  "causation_id": "cause-...",
  "source": "tool-id",
  "payload": {},
  "error": null
}
```

### 17.1 Transport اولیه

برای اجرای محلی، IPC مناسب است:

- Unix Domain Socket در Linux/macOS؛
- Named Pipe در Windows؛
- در صورت نیاز، Local TCP Loopback به‌عنوان Adapter جایگزین.

Protocol باید از Transport جدا باشد. تغییر IPC نباید Tool را مجبور به تغییر قرارداد کند.

MCP یک پروتکل است، نه Runtime: خودش Scheduler، Trigger، Workflow و لایه اجرای مستقل ندارد و اجرا در آن فقط از مسیر Tool Call یک Agent اتفاق می‌افتد. Veytron همان لایه اجرای مستقل را اضافه می‌کند: صدا زننده می‌تواند User، Schedule، Event، Workflow یا Agent باشد. به همین دلیل MCP Serverهای موجود از طریق آداپتور MCP (با `rmcp`، SDK رسمی Rust) به‌عنوان Provider وارد Registry می‌شوند و قرارداد بومی Veytron فقط برای Toolهای Long-lived و Event-producing لازم است؛ برای Toolهای Invocation-oriented پروتکل اختصاصی جدیدی ساخته نمی‌شود.

### 17.2 Framing و هم‌زمانی

Protocol باید مشخص کند پیام‌ها چگونه Frame می‌شوند، پاسخ هر Request چطور Match می‌شود و چند Request هم‌زمان چگونه روی یک Connection مدیریت می‌شوند. استفاده از JSON به‌تنهایی کافی نیست؛ مرز پیام، محدودیت اندازه، Timeout، نسخه و Error Envelope باید دقیق باشند.

### 17.3 Process Supervision

Restart باید محدود و قابل تنظیم باشد. Restart بی‌نهایت می‌تواند CPU و باتری را مصرف کند. بعد از تعداد شکست مشخص، Provider وارد وضعیت `Failed` یا `Degraded` شود و دلیل آن در Catalog و Logs قابل مشاهده باشد.

---

# بخش نهم — سیستم ارتباطات و جایگاه NATS

## 18. چهار نوع ارتباط

Veytron نباید تمام ارتباطات را به یک نوع Message تقلیل دهد.

### 18.1 Command / Request

درخواست انجام یک عمل مشخص با پاسخ:

```text
Execute capability: system.screen_lock
```

باید Request ID، Timeout، Cancellation و Result داشته باشد.

### 18.2 Query

درخواست خواندن وضعیت یا داده:

```text
Get current project
Get tool health
Inspect capability providers
```

Query نباید ناخواسته State را تغییر دهد.

### 18.3 Event

اعلان وقوع اتفاق:

```text
activity.vscode.started
vision.face.identified
system.locked
workflow.completed
```

Event ممکن است چند Subscriber داشته باشد. Publisher نباید Subscriberها را بشناسد.

### 18.4 Stream

داده حجیم و پیوسته:

- Audio frames؛
- Camera frames؛
- Video؛
- Telemetry با نرخ بالا.

Stream را نباید مثل Event معمولی روی Bus عمومی منتشر کرد. برای آن باید Stream Handle، Channel یا Data Plane اختصاصی وجود داشته باشد.

---

## 19. جایگاه دقیق NATS

**NATS حذف نمی‌شود؛ اما API مستقیم Toolها هم نیست.**

جایگاه آن در لایه Messaging/Transport است.

```mermaid
flowchart TB
    T[Tool / Agent / Workflow] --> SDK[Veytron SDK]
    SDK --> RAPI[Runtime Messaging API]
    RAPI --> ROUTER[Runtime Message Router]
    ROUTER --> LOCAL[In-Process Event Bus]
    ROUTER --> IPC[Local IPC Transport]
    ROUTER --> NATS[Optional NATS Transport]
    ROUTER --> REMOTE[Future Remote Transport]
```

### 19.1 چه وقت NATS استفاده می‌شود؟

- وقتی تعداد زیادی Process مستقل باید Event ردوبدل کنند؛
- وقتی نیاز به Pub/Sub بین Processها وجود دارد؛
- وقتی Bridge بین Client و Server لازم است؛
- وقتی Leaf Node و Topology توزیع‌شده واقعاً ارزش عملی ایجاد می‌کنند.

### 19.2 چه وقت NATS استفاده نمی‌شود؟

- برای هر Function Call داخل یک Process؛
- برای انتقال هر Frame خام دوربین؛
- برای جایگزین کردن تمام APIهای Runtime؛
- به‌عنوان Dependency اجباری شروع Client.

### 19.3 اصل معماری

Tool فقط SDK را می‌شناسد. SDK فقط قرارداد Veytron را می‌شناسد. Runtime Transport مناسب را انتخاب می‌کند.

```text
Tool → SDK → Runtime API → Messaging Layer → In-Process / IPC / NATS
```

هیچ Tool نباید به NATS Subject، Connection یا Client وابسته باشد.

### 19.4 NATS و Server

در آینده Client می‌تواند اتصال خروجی امن به Gateway یا NATS Server روی VPS ایجاد کند. Remote Client به Gateway متصل می‌شود و درخواست‌ها از طریق Runtime API به دستگاه هدف می‌رسند. این مسیر باید Authentication ارتباطی، رمزنگاری و Device Identity داشته باشد، اما Server نباید منطق محلی Toolها را اجرا کند.

---

## 20. Event Bus و Event Persistence

Event Bus و ذخیره‌سازی Event دو مسئولیت جدا هستند.

### Event Bus

- Publish/Subscribe؛
- Subscription Filter؛
- Queue محدود برای هر Subscriber؛
- جلوگیری از Block شدن Publisher توسط Subscriber کند؛
- Cancellation و Unsubscribe امن؛
- ثبت خطای Callback؛
- Shutdown بدون Deadlock؛
- تعریف سیاست Overflow مانند Drop، Backpressure یا Disconnect.

### Event Store

قرار نیست تمام Eventها دائماً ذخیره شوند. رویدادهای پرتکرار مانند تغییرات لحظه‌ای Window یا Telemetry ممکن است حجم زیادی تولید کنند.

در آینده Eventها می‌توانند طبقه‌بندی شوند:

- ephemeral؛
- persistent؛
- audit؛
- telemetry؛
- diagnostic.

فقط Eventهایی که Policy ذخیره‌سازی دارند Persist می‌شوند.

---

# بخش دهم — Workflow Engine

## 21. Workflow چیست؟

Workflow یک Tool قابل اجرا و قابل ثبت است که رفتار آن از اتصال Nodeها تشکیل می‌شود. Workflow می‌تواند با Event، Schedule یا درخواست مستقیم شروع شود.

نمونه:

> وقتی کاربر روی یک پروژه در VSCode کار می‌کند، زمان را ثبت کن و هنگام پایان جلسه آن را به Notion ارسال کن.

```mermaid
flowchart TD
    E[activity.vscode.started] --> C{Project is known?}
    C -- No --> U[Ask / Resolve project]
    C -- Yes --> T[Start activity timer]
    T --> W[Wait for activity.vscode.stopped]
    W --> D[Calculate duration]
    D --> N[external.notion.create_or_update]
    N --> F[workflow.completed]
```

Workflow نباید Notion SDK یا VSCode implementation را مستقیم import کند؛ فقط Capabilityها را Invoke می‌کند.

## 22. مدل Graph

Workflow شامل:

- Workflow ID و Version؛
- Trigger؛
- Nodeها؛
- Edgeها؛
- Input/Output Schema؛
- Configuration؛
- Retry/Timeout Policy؛
- Execution State.

Nodeهای پایه:

- `ToolCall`؛
- `Condition`؛
- `Wait`؛
- `EventTrigger`؛
- `Delay`؛
- `Parallel`؛
- `Join`؛
- `Transform`؛
- `Retry`؛
- `Terminate`.

### 22.1 اجرای هم‌زمان

Workflow باید بتواند Branchهای مستقل را موازی اجرا و در نقطه Join نتیجه‌ها را جمع کند.

```mermaid
flowchart TD
    START[Trigger] --> A[Collect Activity]
    A --> B[Read Git Diff]
    A --> C[Read Project Context]
    B --> J[Join]
    C --> J
    J --> L[LLM Summary - Optional]
    L --> N[Write Report]
    N --> END[Completed]
```

اگر LLM در دسترس نباشد، Workflow باید بر اساس Policy مشخص رفتار کند: ادامه با داده خام، اجرای مسیر جایگزین یا توقف بخش هوشمند؛ نه اینکه کل Runtime متوقف شود.

### 22.2 قابلیت‌های اجرایی ضروری

- Sequential و Parallel؛
- Condition و Branch؛
- Wait برای Event؛
- Delay و Schedule؛
- Timeout؛
- Retry با Backoff؛
- Cancellation؛
- Execution ID و State؛
- Persist/Resume برای Workflowهای Durable؛
- Versioning تعریف Workflow؛
- ثبت ورودی، خروجی و خطا برای Debug.

### 22.3 Dynamic Workflow Creation

کاربر می‌تواند با زبان طبیعی درخواست ساخت Workflow بدهد. Agent درخواست را تحلیل می‌کند، Catalog و Knowledge را بررسی می‌کند و یک Graph پیشنهادی می‌سازد.

Workflow جدید باید قبل از فعال‌سازی:

1. از نظر Schema معتبر باشد؛
2. Capabilityهای لازم را داشته باشد؛
3. Dependencyها Resolve شوند؛
4. Graph از نظر Cycle/Deadlock ناخواسته بررسی شود؛
5. نسخه و وضعیت Draft/Active داشته باشد؛
6. قابل مشاهده و قابل ویرایش باشد.

LLM نباید مستقیماً کد دلخواهی در Core اجرا کند. خروجی آن باید یک تعریف Workflow ساختاریافته باشد که Engine آن را Validate و اجرا کند.

---

# بخش یازدهم — Agent و LLM

## 23. Agent چیست؟

Agent یک Tool است که برای رسیدن به هدفی مشخص از Reasoning، Model، Context، Memory و سایر Capabilityها استفاده می‌کند.

نمونه Agentها:

- Coding Agent؛
- Debugging Agent؛
- Research Agent؛
- Productivity Agent؛
- Flow Builder Agent؛
- Project Planning Agent.

Agentها می‌توانند هم‌زمان فعال باشند و از یکدیگر یا از Toolهای پایه استفاده کنند؛ اما تعامل آن‌ها از Runtime API انجام می‌شود.

## 24. LLM به‌عنوان مغز هماهنگ‌کننده

Veytron می‌تواند یک Agent مرکزی یا مجموعه‌ای از Agentهای هماهنگ داشته باشد که درخواست کاربر را تحلیل و Agent مناسب را انتخاب می‌کند.

این «Brain» نباید خود Runtime باشد. نقش آن تصمیم‌گیری زبانی و برنامه‌ریزی است؛ Runtime اجرای واقعی، کشف Capability، وضعیت و خطاها را مدیریت می‌کند.

```mermaid
flowchart TD
    U[User Request] --> B[Coordinator / Reasoning Agent]
    B --> K[Context + Knowledge Query]
    B --> C[Runtime Tool Catalog]
    B --> P[Plan]
    P --> A1[Coding Agent]
    P --> A2[Flow Builder Agent]
    P --> A3[Productivity Agent]
    A1 --> R[Runtime Execution API]
    A2 --> R
    A3 --> R
    R --> T[Tools / Capabilities / Workflows]
    T --> O[Results + Events]
    O --> B
    B --> U2[Final Response / Follow-up Plan]
```

## 25. Tool Catalog برای Agent

Agent نباید Registry داخلی را دریافت کند.

Runtime یک Catalog خواندنی و محدود به اطلاعات لازم ارائه می‌کند:

- Tool ID؛
- نام و توضیح؛
- Capabilityهای قابل استفاده؛
- Input/Output Schema؛
- Availability؛
- وضعیت Health/Lifecycle؛
- نمونه فراخوانی، در صورت نیاز.

Agent از روی Catalog تصمیم می‌گیرد، اما اجرا فقط از طریق Runtime API انجام می‌شود.

```text
Agent → Tool Catalog → Plan → Runtime Execute API → Provider
```

Catalog با Registry یکی نیست؛ Catalog یک Read Model برای مصرف‌کنندگان است.

## 26. Agent Loop

یک Agent می‌تواند چرخه‌ای شبیه این داشته باشد:

```text
Receive task
   ↓
Load relevant context
   ↓
Inspect allowed/available Tool Catalog
   ↓
Ask model for next step
   ↓
Validate requested action
   ↓
Invoke capability through Runtime
   ↓
Observe result/event
   ↓
Update working context
   ↓
Continue / Finish / Ask user
```

این چرخه باید دارای محدودیت زمان، تعداد Iteration، Cancellation و ثبت Trace باشد تا Agent وارد Loop بی‌پایان نشود.

## 27. Optional Model Providers

LLMها باید قابل جایگزینی باشند:

- Local model؛
- Cloud API؛
- OpenAI-compatible endpoint؛
- Providerهای دیگر.

Agent نباید به یک Vendor خاص وابسته باشد. مدل به‌صورت Capability/Provider ارائه می‌شود.

### Streaming

برای پاسخ زنده، Token Stream باید از Execution/Transport پشتیبانی شود؛ اما Stream مدل با Event عادی یکی نیست.

### نبود LLM

اگر LLM موجود نباشد:

- Runtime Start می‌شود؛
- Toolها کار می‌کنند؛
- Workflowهای deterministic اجرا می‌شوند؛
- Eventها Route می‌شوند؛
- Scheduler فعال است؛
- فقط بخش‌های وابسته به Reasoning غیرفعال، Degraded یا مسیر جایگزین می‌گیرند.

---

# بخش دوازدهم — Context، Memory و Knowledge Graph

## 28. چرا Knowledge مهم است؟

Veytron نباید برای هر درخواست فقط متن همان پیام را ببیند. باید شناختی قابل‌به‌روزرسانی از کاربر، پروژه‌ها، محیط کار و رفتارهای مرتبط داشته باشد.

نمونه:

```text
User
 ├── works_on → Project: Veytron
 │      ├── uses_language → Go
 │      ├── uses_language → Rust
 │      ├── repository → local/Veytron
 │      └── uses_tool → VSCode
 ├── prefers → local-first tools
 └── has_work_pattern → evening development
```

این Graph می‌تواند روی تصمیم Agent، انتخاب Tool، ساخت Workflow و Context نهایی تأثیر بگذارد.

## 29. موجودیت‌های Knowledge Graph

موجودیت‌های اولیه پیشنهادی:

- User؛
- Device؛
- Project؛
- Repository؛
- Workspace؛
- Programming Language؛
- Framework؛
- Tool؛
- Agent؛
- Workflow؛
- Task؛
- Preference؛
- Activity Session؛
- Organization/Team در صورت نیاز.

رابطه‌ها باید نوع‌دار و زمان‌مند باشند؛ مثلاً کاربر ممکن است در یک بازه روی پروژه‌ای کار کرده باشد یا Tool خاصی را کنار گذاشته باشد.

## 30. انواع Memory

### 30.1 Episodic Memory

اتفاقات و تجربه‌های زمان‌مند:

- جلسه کاری دیروز؛
- پروژه‌ای که اخیراً باز شده؛
- Workflowی که اجرا شده؛
- خطایی که Agent حل کرده.

### 30.2 Semantic Memory

دانسته‌های نسبتاً پایدار:

- پروژه Veytron با Rust نوشته می‌شود؛
- Repository در مسیر مشخصی قرار دارد؛
- کاربر از یک IDE استفاده می‌کند.

### 30.3 Procedural Memory

رویه‌ها و ترجیح‌های اجرایی:

- هنگام شروع پروژه چه Toolهایی باز شوند؛
- گزارش روزانه چگونه ساخته شود؛
- برای اجرای تست‌ها چه دستورهایی استفاده شوند.

### 30.4 Project Memory

اطلاعات اختصاصی هر پروژه:

- ساختار Repository؛
- زبان‌ها و Frameworkها؛
- تصمیم‌های معماری؛
- کارهای جاری؛
- تاریخچه تغییرات و خطاها.

## 31. Context Engine

Knowledge Graph مخزن دانش است؛ Context Engine مسئول انتخاب اطلاعات مرتبط برای یک درخواست مشخص است.

ورودی‌های Context Engine می‌توانند شامل:

- User request؛
- Current active application؛
- Current project؛
- Current workspace/repository؛
- Recent events؛
- Relevant memories؛
- Available capabilities؛
- Active workflows؛
- Session state.

Context Engine نباید تمام داده‌های کاربر را به هر Agent یا LLM بدهد. باید Context متناسب با Task و محدودیت Token/Resources بسازد.

## 32. یادگیری و تغییر رفتار

Veytron می‌تواند از تعامل‌ها و الگوهای کاربر، Preference یا Relationship جدید استخراج کند؛ اما باید بین «مشاهده قطعی» و «استنباط مدل» تمایز بگذارد.

Knowledge باید امکان ثبت موارد زیر را داشته باشد:

- Source؛
- Confidence؛
- Timestamp؛
- Validity Period؛
- Confirmed/Observed/Inferred status.

Agent نباید یک حدس را بدون برچسب به‌عنوان واقعیت دائمی ذخیره کند.

---

# بخش سیزدهم — داده و ذخیره‌سازی

## 33. Storage Strategy

یک دیتابیس واحد الزاماً برای تمام انواع داده مناسب نیست. Storage باید بر اساس نوع بار کاری انتخاب شود.

### 33.1 Operational Metadata

برای داده‌های تراکنشی و کوچک:

- Installed Tool descriptors؛
- Tool configuration؛
- Workflow definitions؛
- Agent configuration؛
- Runtime settings؛
- migrations/version state.

یک Embedded transactional database مانند SQLite می‌تواند انتخاب مناسبی باشد.

### 33.2 DuckDB

DuckDB برای داده‌های تحلیلی و حجیم محلی مناسب است:

- Activity sessions؛
- Application usage؛
- Window/application telemetry؛
- Network usage؛
- Tool/Workflow execution analytics؛
- گزارش‌های زمانی.

DuckDB نباید بدون بررسی برای تمام Stateهای پرتغییر عملیاتی یا تمام روابط Knowledge Graph به کار گرفته شود.

### 33.3 Filesystem / Object Storage

برای:

- مدل‌ها؛
- تصاویر و Captureها؛
- فایل صوتی؛
- Artifactهای Agent؛
- خروجی پردازش؛
- Packageهای Tool.

### 33.4 Knowledge Store

در نسخه اول می‌تواند روی جداول رابطه‌ای و Indexهای مناسب ساخته شود. اگر بعداً Vector Search یا Graph Query پیچیده لازم شد، یک Backend تخصصی به‌صورت اختیاری اضافه شود.

### 33.5 اصل جداسازی

```text
Runtime API
  ├── Operational Store
  ├── Analytics Store (DuckDB)
  ├── Knowledge Store
  └── Asset Store (Filesystem)
```

Toolها نباید مستقیم Database داخلی Veytron را دستکاری کنند، مگر اینکه Tool خودش مالک یک Data Store اختصاصی باشد. دسترسی به داده مشترک باید از قراردادهای SDK/Capability انجام شود.

---

# بخش چهاردهم — UI و ارتباط با Runtime

## 34. چند UI برای یک Runtime

Veytron باید بتواند چند Interface داشته باشد:

- Desktop UI؛
- CLI؛
- Web UI؛
- Mobile App؛
- IDE Extension؛
- Remote Client.

تمام این‌ها Client هستند و از Runtime API استفاده می‌کنند.

### 34.1 Slint Desktop UI

Slint انتخاب اولیه Desktop UI است. Core و UI هر دو Rust هستند و می‌توانند crate مشترک تایپ‌ها داشته باشند، اما جدایی آن‌ها معماری است، نه زبانی: UI یک Client مستقل می‌ماند و از Runtime API استفاده می‌کند تا CLI، Web و Mobile همان قرارداد را مصرف کنند.

```text
Slint Desktop Application
          │
          │ Local Runtime API
          ▼
Veytron Runtime (Rust)
```

ارتباط محلی می‌تواند از IPC نسخه‌بندی‌شده استفاده کند. حالت Embedded (UI و Runtime در یک Process) در آینده ممکن است، به شرطی که از همان Runtime API عبور کند و منطق Runtime داخل UI کپی نشود.

### 34.2 UI نباید مالک Logic باشد

UI فقط:

- داده را نمایش می‌دهد؛
- درخواست می‌فرستد؛
- Event/Progress را دریافت می‌کند؛
- تنظیمات را تغییر می‌دهد؛
- Workflow و Agent را مدیریت می‌کند.

منطق اصلی در Runtime، Tool، Agent و Workflow باقی می‌ماند.

---

# بخش پانزدهم — امنیت، حریم خصوصی و پایداری

## 35. بدون RBAC، اما نه بدون امنیت

تصمیم محصول این است که Veytron در نسخه فعلی یک Permission/RBAC System عمومی برای مدیریت سطح دسترسی Toolها نداشته باشد. Capability در این معماری به معنی مجوز امنیتی نیست؛ به معنی قرارداد عملکردی و Dependency است.

با این حال حداقل امنیت اجرایی همچنان لازم است:

- IPC محلی فقط برای کاربر/Session مجاز قابل دسترسی باشد؛
- اتصال Remote رمزنگاری و احراز هویت ارتباطی داشته باشد؛
- Secretها در Log، Manifest یا Event منتشر نشوند؛
- Tokenها در یک Secret Store مناسب نگهداری شوند؛
- مسیر Executableها اعتبارسنجی شود؛
- Processهای خارجی با آرگومان و Environment کنترل‌شده اجرا شوند؛
- خروجی Tool قبل از مصرف در سیستم Validate شود؛
- Toolهای ناشناخته از Packageهای نصب‌نشده اجرا نشوند.

این‌ها زیرساخت امنیت و پایداری هستند، نه یک سیستم Permission مدیریتی.

## 36. Privacy by Design

به‌ویژه برای Camera، Microphone، Activity Tracking و Clipboard:

- پردازش تا حد امکان محلی باشد؛
- Capture خام بدون نیاز ذخیره نشود؛
- Retention قابل تنظیم باشد؛
- کاربر بتواند قابلیت‌های حساس را از UI فعال/غیرفعال کند؛
- داده‌ای به Server منتقل نشود مگر کاربر صریحاً Sync/Remote آن را انتخاب کرده باشد.

این‌ها قواعد طراحی محصول‌اند و نباید به‌اشتباه به معنی افزودن RBAC باشند.

## 37. Failure Isolation

خرابی هر Tool باید تا حد امکان محدود به همان Tool بماند.

```text
Vision Process crashes
       │
       ├── Vision: Failed / Restarting
       ├── Runtime: Running
       ├── Activity Tool: Running
       ├── Scheduler: Running
       └── Other Workflows: Continue if independent
```

Dependencyهای وابسته به Tool خراب باید به وضعیت Degraded یا Blocked بروند؛ اجزای نامرتبط نباید متوقف شوند.

---

# بخش شانزدهم — Performance، زبان‌ها و Deployment

## 38. هدف سخت‌افزاری

Core باید روی سیستم‌های زیر قابل اجرا باشد:

- Linux Desktop؛
- Windows؛
- macOS؛
- Raspberry Pi و ARM64 Linux.

«بدون مشکل روی Raspberry Pi» باید با Profileهای مشخص آزموده شود. اجرای Runtime پایه با اجرای هم‌زمان مدل‌های بزرگ AI یکسان نیست.

### 38.1 Core Profile

باید سبک باشد و بدون موارد زیر اجرا شود:

- LLM؛
- Python؛
- GPU؛
- NATS؛
- اینترنت؛
- Server.

### 38.2 Optional Workload Profile

Vision، Speech، LLM و مدل‌های بزرگ به‌صورت اجزای اختیاری نصب و اجرا می‌شوند. Runtime باید بتواند آن‌ها را فعال، غیرفعال یا در Process مستقل اجرا کند.

## 39. زبان‌های پیاده‌سازی

### Rust — Runtime Core

Rust زبان اصلی Core است:

- Runtime؛
- Registry؛
- Resolver؛
- Provider Manager؛
- Executor؛
- Lifecycle؛
- Event System؛
- Tool Host؛
- Scheduler؛
- Runtime API؛
- Discovery؛
- Config/State.

دلیل انتخاب: ایمنی حافظه و هم‌زمانی در سطح کامپایل، قراردادهای تایپ‌دار برای Capability و Lifecycle، مصرف Idle کم برای Daemon همیشه‌روشن و Raspberry Pi، باینری مستقل بدون GC، و هم‌زبانی با Slint UI و ابزارهای System-level.

هزینه‌های پذیرفته‌شده: سرعت توسعه اولیه کمتر، زمان کامپایل بیشتر، و نبود Plugin بومی شخص ثالث به دلیل نبود ABI پایدار (بخش ۱۰).

انتخاب‌های اکوسیستم که از روز اول قفل می‌شوند: Tokio برای async، `serde` و `schemars` برای قراردادها، `tracing` برای لاگ و Trace، `clap` برای CLI، `rmcp` برای آداپتور MCP و `thiserror` برای خطای دامنه. `anyhow` فقط در لبه باینری مجاز است.

### Go — Tool و Connector

Go برای Toolهایی مناسب است که توسعه سریع، Networking و Process Management ساده می‌خواهند؛ مثل Connectorها و ابزارهای شبکه‌ای. Go زبان Core نیست و هیچ قرارداد عمومی نباید به آن وابسته باشد.

### Python — اکوسیستم AI/ML

Python زمانی استفاده شود که اکوسیستم مدل یا کتابخانه مزیت واقعی دارد:

- مدل‌های Vision؛
- Speech؛
- مدل‌های ML؛
- Research/Experimental AI.

Python نباید Dependency اجباری Core یا نصب پایه Veytron باشد.

### اصل Polyglot

زبان ابزار برای Runtime بی‌اهمیت است؛ اما چندزبانه بودن به‌خودی‌خود هدف نیست. هر Tool باید با زبانی نوشته شود که برای آن قابلیت، بهترین موازنه توسعه، مصرف منابع و نگهداری را دارد.

## 40. Packaging و تجربه نصب

هدف محصول نهایی این است که کاربر یک فایل نصبی یا بسته نصب ساده دریافت کند و مجبور نباشد Rust، Go، Python، NATS یا Dependencyهای داخلی را دستی نصب کند.

### 40.1 نصب پایه

نصب پایه شامل:

- Veytron Runtime executable؛
- ابزارهای پایه ضروری؛
- Runtime configuration؛
- Local API/IPC؛
- Desktop UI در صورت انتخاب نسخه Desktop.

### 40.2 Optional Components

- Vision Worker؛
- Speech Worker؛
- LLM Runtime؛
- مدل‌ها؛
- Connectorها؛
- Toolهای Community.

مدل‌های بسیار حجیم می‌توانند جداگانه و با انتخاب کاربر دانلود شوند؛ این موضوع با ارائه یک Installer واحد برای محصول تناقض ندارد.

### 40.3 خروجی‌های توزیع

- Linux: بسته‌های مناسب توزیع‌ها یا AppImage/روش نصب منتخب؛
- Windows: Installer؛
- macOS: App Bundle/Installer؛
- Raspberry Pi: ARM64 package و در صورت نیاز ARMv7 build.

### 40.4 اصل نصب

کاربر باید یک محصول نصب کند؛ نه مجموعه‌ای از پروژه‌های زبان‌های مختلف. Runtime مسئول پیدا کردن Componentهای نصب‌شده و نمایش وضعیت آن‌هاست.

---

# بخش هفدهم — ساختار Repository

## 41. Single Repository

Veytron یک Monorepo است. Core، SDK، Protocol، Toolهای رسمی، Agentها، Workflowها، UI و اسناد در یک Repository نگهداری می‌شوند؛ اما مرزهای Crate و Process مستقل باقی می‌مانند.

ساختار پیشنهادی هدف، یک Cargo Workspace است:

```text
veytron/
├── crates/
│   ├── veytron-core/       # دامنه خالص sync: Capability, Descriptor, Lifecycle, Health, Errors
│   ├── veytron-protocol/   # Envelope و پیام‌های عمومی روی سیم
│   ├── veytron-runtime/    # Registry, Resolver, Provider, Executor, Events, Scheduler, Catalog
│   ├── veytron-host/       # Process Host, IPC, Supervision
│   ├── veytron-store/      # SQLite, Migration, State
│   ├── veytron-sdk/        # SDK عمومی توسعه‌دهنده Tool در Rust
│   ├── veytron-mcp/        # آداپتور MCP با rmcp
│   └── veytron-cli/        # باینری نهایی: Daemon + CLI
├── tools/
│   ├── system/             # Official system tools
│   ├── activity/           # Activity tools
│   ├── vision/             # Vision tools
│   ├── audio/              # Audio tools
│   ├── developer/          # Git/IDE/terminal tools
│   └── integrations/       # External connectors
├── agents/                 # Official Agent definitions/implementations
├── workflows/              # Bundled Workflow definitions
├── ui/
│   ├── desktop/            # Slint client
│   └── mobile/             # Future mobile client
├── server/                 # Optional Remote Server
├── schemas/                # Shared schemas and protocol definitions
├── docs/
│   ├── architecture/
│   ├── adr/
│   ├── rfc/
│   └── development/
├── packaging/              # Installers and build scripts
├── tests/
│   ├── integration/
│   ├── e2e/
│   └── fixtures/
├── Cargo.toml              # Workspace
├── Cargo.lock
├── README.md
└── LICENSE
```

این ساختار Target است، نه الزام ایجاد فوری تمام Directoryها. هر Crate فقط زمانی ساخته شود که مسئولیت و مرز واقعی داشته باشد؛ ماژول‌های داخلی `veytron-runtime` تا وقتی مرز واقعی پیدا نکرده‌اند Crate جدا نمی‌شوند.

### 41.1 قواعد Dependency

- Toolهای خارجی فقط `veytron-sdk` و `veytron-protocol` عمومی را می‌شناسند.
- مرز Crate این قواعد را در کامپایل enforce می‌کند؛ Tool خارجی اصلاً به Crateهای داخلی دسترسی ندارد.
- Runtime نباید Toolهای محصولی را Import کند.
- Agent و Workflow از Runtime API/SDK استفاده می‌کنند، نه Registry داخلی.
- UI فقط Runtime API را مصرف می‌کند.
- Server با Protocol/Remote API ارتباط می‌گیرد و به Implementation محلی Toolها دسترسی مستقیم ندارد.
- `veytron-core` به هیچ Crate دیگری از Workspace وابسته نیست و IO و async ندارد.

# بخش هجدهم — APIهای مرزی

## 42. Runtime API

Runtime API باید عملیات سطح بالا ارائه دهد:

- `ListTools`؛
- `InspectTool`؛
- `ListCapabilities`؛
- `InspectCapability`؛
- `GetCatalog`؛
- `ExecuteTool`؛
- `ExecuteCapability`؛
- `StartTool` / `StopTool`؛
- `GetToolStatus`؛
- `GetToolHealth`؛
- `SubscribeEvents`؛
- `GetRuntimeStatus`؛
- `ListExecutions`؛
- `ManageWorkflow` در نسخه‌های بعدی.

API عمومی نباید این موارد را بیرون بدهد:

- Pointer به Registry؛
- Executor concrete؛
- Resolver داخلی؛
- Event Bus concrete؛
- Process Manager داخلی.

## 43. SDK

SDK API توسعه‌دهنده Tool است. حداقل باید امکان این موارد را بدهد:

- دریافت Request Context؛
- مشاهده Manifest/Identity خود Tool؛
- Invoke کردن Capability؛
- Publish کردن Event؛
- Subscribe به Event در صورت پشتیبانی قرارداد؛
- دریافت Config؛
- خواندن/نوشتن State محدوده Tool؛
- گزارش Health؛
- Logging؛
- دریافت Stream Handle در صورت نیاز.

SDK نباید NATS، Registry یا Executor داخلی را expose کند.

SDK اول Rust است (`veytron-sdk`). SDK زبان‌های دیگر، از جمله Python، بعداً روی همان Protocol نسخه‌بندی‌شده ساخته می‌شوند و نباید قرارداد متفاوتی تعریف کنند. MCP Serverها بدون SDK و از طریق آداپتور MCP وارد سیستم می‌شوند.

---

# بخش نوزدهم — راه‌اندازی و خاموش‌سازی Runtime

## 44. Startup Sequence

```mermaid
flowchart TD
    A[Process Start] --> B[Load Defaults + Config]
    B --> C[Initialize Core Subsystems]
    C --> D[Initialize Local Messaging]
    D --> E[Discover Tool Manifests]
    E --> F[Validate + Normalize]
    F --> G[Register Descriptors]
    G --> H[Resolve Required Dependencies]
    H --> I[Select Providers]
    I --> J[Start Enabled Long-lived Tools]
    J --> K[Start Scheduler + Health Monitor]
    K --> L[Build/Update Catalog]
    L --> M[Publish runtime.ready]
```

خطای یک Tool نباید لزوماً Startup کل Runtime را Fail کند. باید میان خطای Fatal در Core و خطای یک Component اختیاری تمایز وجود داشته باشد.

## 45. Shutdown Sequence

```text
runtime.stop requested
  ↓
stop accepting new work
  ↓
cancel or drain active executions by policy
  ↓
stop scheduler and triggers
  ↓
stop dependent workflows/agents/tools in safe reverse order
  ↓
shutdown process hosts
  ↓
flush critical state
  ↓
close event/messaging resources
  ↓
release resources
  ↓
runtime.stopped
```

Start/Stop باید idempotent یا دارای خطای وضعیت روشن باشند. Shutdown باید Timeout داشته باشد و روی Process خراب یا Callback گیرکرده برای همیشه متوقف نشود.

---

# بخش بیستم — کیفیت، تست و معیارهای پذیرش

## 46. Testing Strategy

### Unit Tests

برای هر Subsystem:

- Registry و Descriptor validation؛
- Capability compatibility؛
- Resolver graph و Cycle؛
- Provider selection؛
- Lifecycle transitions؛
- Health transitions؛
- Event filtering، cancellation و backpressure؛
- Scheduler timing/cancel؛
- Workflow graph validation و execution؛
- Agent catalog/context/invocation؛
- Configuration parsing و validation.

### Integration Tests

- Discovery Manifest → Registry؛
- Register → Resolve → Start → Execute → Event → Stop؛
- Tool A از Capability Tool B استفاده کند بدون Import مستقیم؛
- Out-of-Process Tool با Protocol واقعی اجرا شود؛
- Crash یک Process، Runtime را متوقف نکند؛
- Catalog پس از تغییر Health/Lifecycle به‌روز شود؛
- Workflow دو Branch موازی را اجرا و Join کند.

### End-to-End Acceptance Test

یک Tool مستقل با زبان متفاوت (مثلاً یک Process کوچک Go یا Python) بساز که فقط Test Fixture باشد، نه قابلیت محصولی. Runtime باید آن را از Manifest کشف کند، Handshake انجام دهد، Capability آن را Resolve کند، Execute بفرستد، Event دریافت کند و به‌درستی Shutdown کند.

### Rust Quality Gates

در هر مرحله اصلی:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release
cargo deny check
cargo audit
```

ایمنی هم‌زمانی از سیستم تایپ و مالکیت می‌آید و معادل مستقیم `go test -race` وجود ندارد؛ برای سناریوهای هم‌زمانی حساس می‌توان از `loom` استفاده کرد. تست‌ها باید سناریوهای هم‌زمانی واقعی، Cancellation و Shutdown را پوشش دهند. حداقل نسخه Rust پشتیبانی‌شده (MSRV) در ADR مشخص و در CI آزموده می‌شود.

## 47. Performance Tests

حداقل شاخص‌های قابل اندازه‌گیری:

- Startup time بدون Tool اختیاری؛
- RAM مصرفی Core در حالت Idle؛
- CPU مصرفی Runtime در حالت Idle؛
- تعداد Event در ثانیه؛
- تأخیر Event داخلی؛
- تعداد Toolهای Registerشده؛
- تعداد Execution هم‌زمان؛
- هزینه Process Host؛
- مصرف حافظه در Event Queue و Streamها.

به‌جای حدس زدن، برای Desktop و Raspberry Pi یک Baseline واقعی تعریف شود.

---

# بخش بیست‌ویکم — نقشه پیاده‌سازی

## 48. فازبندی پیشنهادی

فازها بر اساس وابستگی معماری چیده شده‌اند. لازم نیست هر فاز تمام جزئیات محصول را تکمیل کند.

### Phase 0 — Architecture Baseline

- تثبیت این سند؛
- ثبت ADRهای اصلی؛
- مشخص کردن Package Dependency Graph؛
- حذف تناقض میان README و معماری واقعی.

**خروجی:** تصمیم‌های اصلی مستند و قابل ارجاع.

### Phase 1 — Runtime Core Stabilization

- Tool Manifest/Descriptor؛
- Capability Contract و Version؛
- Registry metadata-only؛
- Resolver و Provider Selector؛
- Provider Manager؛
- Execution Engine؛
- Lifecycle/Health؛
- Runtime Start/Stop؛
- Runtime API Facade؛
- Catalog read model.

**معیار پایان:** Tool نمونه بدون منطق اختصاصی در Core Register و Execute شود.

### Phase 2 — SDK و Tool Protocol

- SDK عمومی؛
- Protocol versioning؛
- Request/Response/Event Envelope؛
- Context propagation؛
- Error model؛
- Cancellation/Timeout؛
- نمونه Tool مستقل برای تست.

**معیار پایان:** یک Tool مستقل بتواند بدون Import کردن Runtime داخلی با Core تعامل کند.

### Phase 3 — Process Host و Dynamic Discovery

- Manifest Scanner؛
- Manifest Validator؛
- Process Host واقعی؛
- IPC؛
- Handshake؛
- Execute/Response؛
- Event forwarding؛
- Heartbeat؛
- Graceful Shutdown؛
- Crash detection و bounded restart.

**معیار پایان:** Runtime بتواند Tool خارج از Process و مستقل از زبان را کشف و اجرا کند.

### Phase 4 — Event و Scheduler Production Foundation

- Event Bus مقاوم؛
- Bounded queues و overflow policy؛
- Event filters؛
- Event Store policy boundary؛
- Scheduler؛
- Delayed و recurring jobs؛
- Shutdown-safe execution.

**معیار پایان:** Eventها و Scheduleها بدون LLM و بدون NATS کار کنند.

### Phase 5 — Workflow Engine

- Graph schema؛
- Node/Edge validation؛
- sequential/parallel؛
- condition؛
- wait/event trigger؛
- join؛
- retry/timeout/cancel؛
- execution history؛
- persistence و resume برای Workflowهای Durable.

**معیار پایان:** یک Workflow چندمرحله‌ای مستقل از Toolهای خاص قابل تعریف و اجرا باشد.

### Phase 6 — Agent Runtime و LLM Abstraction

- Agent-as-Tool؛
- Tool Catalog؛
- Model Provider contract؛
- Agent loop؛
- Tool calling؛
- Context؛
- Cancellation و iteration limits؛
- Model fallback policy.

**معیار پایان:** Agent از طریق Catalog Capabilityها را انتخاب و فقط از Runtime API اجرا کند.

### Phase 7 — Context و Knowledge

- User/Device/Project/Repository entities؛
- typed relationships؛
- episodic/semantic/procedural/project memory؛
- Context assembly؛
- source/confidence/timestamp؛
- retrieval؛
- data retention.

**معیار پایان:** Agent با Context پروژه و کاربر کار کند، بدون اینکه تمام دیتابیس را مستقیم بخواند.

### Phase 8 — اولین Toolهای محصولی

ترتیب پیشنهادی:

1. `system.info`؛
2. `system.screen_lock` برای Platformهای پشتیبانی‌شده؛
3. `activity.window`؛
4. `activity.vscode`؛
5. `filesystem` و `git`؛
6. `vision.face_detection` و `vision.face_identity`؛
7. `speech.to_text`؛
8. `external.notion` یا Connector مشابه.

هر Tool باید از SDK/Protocol استفاده کند و Core نباید برای آن تغییر کند.

### Phase 9 — Slint Desktop Client

- اتصال از طریق Runtime API؛
- Tool Catalog و Status؛
- Agent conversation؛
- Workflow management؛
- Activity Dashboard؛
- Configuration؛
- Logs/Diagnostics.

### Phase 10 — Remote Server و Mobile

- Remote Gateway؛
- Device identity؛
- ارتباط خروجی امن Client؛
- Sync انتخابی؛
- Remote API؛
- Mobile UI؛
- Optional NATS bridge/Leaf topology در صورت توجیه عملی.

### Phase 11 — Packaging و Release

- Build matrix؛
- Linux/Windows/macOS packaging؛
- ARM64 Raspberry Pi؛
- Tool package management؛
- Model manager؛
- Update/rollback؛
- Installer؛
- upgrade migration tests.

---

# بخش بیست‌ودوم — Invariantهای غیرقابل نقض

## 49. قوانین معماری Veytron

1. **Runtime نباید منطق محصولی Toolها را بداند.**
2. **Registry فقط Metadata/Descriptor نگه می‌دارد، نه Instance اجرایی.**
3. **Toolها به Capability وابسته‌اند، نه Tool ID مشخص.**
4. **Provider Selection از Registry و Executor جدا است.**
5. **Lifecycle از Invocation جدا است.**
6. **Long-lived Tool در هر Execute دوباره Initialize/Shutdown نمی‌شود.**
7. **Agent و Workflow از همان Tool Execution Contract استفاده می‌کنند.**
8. **LLM یک Dependency اجباری Runtime نیست.**
9. **Toolها مستقیماً NATS را نمی‌شناسند.**
10. **UI به Runtime داخلی وابسته نیست.**
11. **Server برای اجرای محلی لازم نیست.**
12. **Toolهای Out-of-Process باید Crash-Isolated باشند.**
13. **Event Bus نباید Publisher را به Subscriber وابسته کند.**
14. **Stream داده حجیم با Event معمولی یکی نیست.**
15. **Configuration پایدار با Runtime State موقت متفاوت است.**
16. **Knowledge Store با Runtime State یکی نیست.**
17. **Catalog یک Read Model است، نه Registry عمومی.**
18. **Core نباید بر اساس Tool ID یا نام Agent/Workflow شرط اختصاصی داشته باشد.**
19. **افزودن Tool جدید نباید نیازمند تغییر Core باشد.**
20. **هر Protocol عمومی باید نسخه‌بندی و تست سازگاری داشته باشد.**
21. **صدا زننده Capability از خود Capability جداست؛ User، Schedule، Event، Workflow و Agent از یک مسیر اجرا عبور می‌کنند و اجرا به Agent وابسته نیست.**
22. **Plugin شخص ثالث In-Process وجود ندارد؛ توسعه‌پذیری از مسیر Out-of-Process و MCP است.**

---

# بخش بیست‌وسوم — چیزهایی که Veytron نیست

## 50. مرزبندی منفی

Veytron صرفاً این‌ها نیست:

- Chatbot؛
- Wrapper برای API یک LLM؛
- یک Coding Agent؛
- یک Plugin Loader ساده؛
- یک Workflow Automation App؛
- یک Activity Tracker؛
- یک Vision Application؛
- یک Desktop UI؛
- یک NATS Application.

این‌ها می‌توانند بخشی از Veytron یا Toolهای آن باشند، اما هویت اصلی سیستم نیستند.

**هویت اصلی Veytron، Runtime و قراردادهایی است که اجرای مستقل و ترکیب قابلیت‌ها را ممکن می‌کنند.**

---

# بخش بیست‌وچهارم — وضعیت فعلی و شکاف‌ها

## 51. وضعیت فعلی

در زمان نگارش نسخه ۲٫۰ هیچ کدی وجود ندارد. پروژه کاملاً در مرحله طراحی و ایده‌پردازی است؛ Repository گویی توصیف‌شده در نسخه ۱٫۰ این سند وجود خارجی ندارد و مبنای هیچ تصمیمی نیست.

نقطه شروع پیاده‌سازی، فاز ۰ و ۱ بخش ۴۸ است: تثبیت ADRها و ساخت اسکلت Cargo Workspace با `veytron-core` و `veytron-runtime`.

### 51.1 مواردی که باید با Code Review و Integration Test تأیید شوند

- آیا Registry واقعاً فقط Descriptor نگه می‌دارد؟
- آیا Provider Manager چرخه عمر Instanceها را مدیریت می‌کند؟
- آیا Provider selection از `providers[0]` مستقل است؟
- آیا Long-lived Tool فقط یک‌بار Initialize می‌شود؟
- آیا Process Host واقعاً Process فرزند اجرا و Handshake می‌کند؟
- آیا Dynamic Discovery از پوشه نصب‌شده Manifest می‌خواند؟
- آیا Catalog با Health/Lifecycle تغییر می‌کند؟
- آیا Runtime Start/Stop واقعی و idempotent است؟
- آیا Workflow Graph واقعاً اجرا می‌شود یا فقط Struct تعریف شده؟
- آیا Agent از Catalog استفاده می‌کند و به Registry دسترسی ندارد؟
- آیا Tool چندزبانه با Protocol مستقل از Rust اجرا می‌شود؟
- آیا MCP Server موجود از طریق آداپتور MCP به‌عنوان Provider کار می‌کند؟
- آیا Process Crash، Timeout و Cancellation در تست واقعی پوشش داده شده‌اند؟

### 51.2 معیار تشخیص Placeholder از قابلیت واقعی

وجود فایل `host.rs` به معنی Process Host نیست. وجود `workflow.rs` به معنی Workflow Engine نیست. وجود `discovery.rs` به معنی Dynamic Discovery کامل نیست.

هر قابلیت زمانی کامل است که:

1. رفتار اجرایی واقعی داشته باشد؛
2. خطاهای محتمل را مدیریت کند؛
3. Lifecycle و Shutdown مشخص داشته باشد؛
4. تست Unit داشته باشد؛
5. در صورت نیاز تست Integration/E2E داشته باشد؛
6. مستنداتش با رفتار واقعی منطبق باشند.

# بخش بیست‌وپنجم — تصمیم‌های معماری باز و ADRهای لازم

## 52. ADRهای پیشنهادی

تصمیم‌های زیر باید در اسناد `docs/adr/` ثبت شوند:

- انتخاب Rust برای Runtime Core؛
- مدل هم‌زمانی Tokio: Actor برای زیرسیستم‌های حالت‌مند، RwLock برای Registry، دامنه sync خالص؛
- In-Process فقط Built-in و مسیر آینده WASM برای Plugin؛
- آداپتور MCP به‌عنوان مسیر ورود Toolهای Invocation-oriented و قرارداد بومی فقط برای Toolهای Long-lived/Event-producing؛
- انتخاب SQLite با rusqlite در برابر sqlx؛
- Framing پروتکل: Length-Delimited در برابر JSON Lines؛
- MSRV و سیاست به‌روزرسانی Toolchain؛
- Tool به‌عنوان موجودیت واحد اجرایی؛
- Capability-based dependency؛
- Registry metadata-only؛
- Descriptor/Provider/Instance separation؛
- Lifecycle در مقابل Invocation؛
- In-Process و Out-of-Process hosting؛
- Protocol و IPC اولیه؛
- Event و Stream separation؛
- جایگاه Optional NATS؛
- Catalog به‌عنوان Read Model؛
- Client/Server boundary؛
- Slint UI به‌عنوان Client مستقل؛
- Storage split: operational / analytics / assets / knowledge؛
- LLM optional؛
- عدم وجود RBAC/Permission Management در Scope فعلی.

## 53. تصمیم‌هایی که باید با اندازه‌گیری گرفته شوند

این موارد نباید صرفاً بر اساس علاقه فناوری انتخاب شوند:

- نیاز واقعی به NATS در نسخه محلی؛
- انتخاب SQLite یا Storage جایگزین برای Operational Metadata؛
- نیاز به Vector Database؛
- مدل دقیق Durable Workflow؛
- زبان هر Tool؛
- حداقل سخت‌افزار Raspberry Pi؛
- UI transport؛
- سیاست ذخیره‌سازی Eventها.

---

# بخش بیست‌وششم — تعریف موفقیت پروژه

## 54. Veytron چه زمانی به Runtime قابل اتکا رسیده است؟

زمانی که بتوانیم بدون تغییر Core این سناریو را اجرا کنیم:

1. یک توسعه‌دهنده Tool جدیدی با Go، Rust یا Python می‌سازد.
2. Tool یک Manifest معتبر ارائه می‌دهد.
3. کاربر آن را نصب می‌کند.
4. Runtime آن را Discover و Register می‌کند.
5. Capabilityهای آن در Catalog ظاهر می‌شوند.
6. Dependencyهای آن Resolve می‌شوند.
7. Provider مناسب انتخاب می‌شود.
8. Host آن را Start می‌کند.
9. Tool Event منتشر می‌کند و Request دریافت می‌کند.
10. Agent یا Workflow از Capability آن استفاده می‌کند.
11. Tool بدون اطلاع از Consumerها کار می‌کند.
12. اگر Process آن Crash کند، Runtime و Toolهای مستقل به کار ادامه می‌دهند.
13. UI می‌تواند وضعیت آن را مشاهده و کنترل کند.
14. اگر LLM، اینترنت یا Server در دسترس نباشند، قابلیت‌های مستقل همچنان فعال‌اند.

## 55. معیار نهایی معماری

معیار اصلی موفقیت تعداد Packageها یا خطوط کد نیست. معیار این است:

> آیا می‌توان یک قابلیت جدید را با رعایت SDK/Protocol اضافه کرد، بدون اینکه Runtime، Registry، Resolver و Executor برای نام یا منطق آن قابلیت تغییر کنند؟

اگر پاسخ در تست واقعی مثبت باشد، Veytron به هدف اصلی معماری خود نزدیک شده است.

---

# جمع‌بندی نهایی

Veytron یک دستیار هوشمند دائمی برای کاربر است، اما از نظر فنی یک Runtime محلی و توسعه‌پذیر است که ابزارها، مدل‌ها، Agentها و Workflowها را در قالب یک قرارداد مشترک مدیریت می‌کند.

Toolها قابلیت‌های واقعی را ارائه می‌کنند. Capabilityها قراردادهای مشترک‌اند. Providerها پیاده‌سازی‌ها را اجرا می‌کنند. Registry می‌گوید چه چیزی وجود دارد. Resolver می‌گوید وابستگی‌ها چگونه تأمین می‌شوند. Executor درخواست‌ها را اجرا می‌کند. Lifecycle و Health وضعیت اجزا را کنترل می‌کنند. Event System و Messaging اجزا را از وقوع اتفاقات مطلع می‌کنند. Workflow Engine رفتارهای چندمرحله‌ای را ترکیب می‌کند. Agentها با کمک LLM تصمیم می‌گیرند چه کاری انجام شود. Knowledge و Context به سیستم کمک می‌کنند کاربر و پروژه‌هایش را بشناسد.

Client محل اصلی اجراست. Server فقط خدمات Remote و نگهداری/Sync انتخابی را فراهم می‌کند. UIها Clientهای قابل تعویض‌اند. Rust زبان اصلی Runtime است و Toolها می‌توانند با زبان‌های مختلف نوشته شوند. NATS یک Transport اختیاری است، نه هویت معماری.

**اصل نهایی Veytron:**

> **The Runtime stays stable. Capabilities evolve. Agents reason. Workflows compose. Tools execute. Knowledge provides context. The user remains in control of the experience.**
