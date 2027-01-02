# zcode-acp

Standalone **Rust ACP adapter for ZCode**: Coding Plan, Start Plan, personal providers and quota commands. Works independently of BB.

Самостоятельный **Rust-адаптер ACP для ZCode**: Coding Plan, Start Plan, личные провайдеры и команды квот. Работает без BB.

- [English documentation](https://ichinya.github.io/bb-plugin-zcode/en/runtime.html)
- [Документация на русском](https://ichinya.github.io/bb-plugin-zcode/ru/runtime.html)
- [BB plugin](https://github.com/ichinya/bb-plugin-zcode)

```sh
cargo build --release --locked
cargo install --path . --locked
zcode-acp --doctor
zcode-acp --permission=accept-edits
zcode-acp usage --plan start --json
```

## Plan approval and questions / Утверждение плана и вопросы

BB and other ACP clients that advertise `clientCapabilities.elicitation.form` receive interactive forms via `elicitation/create`. For `ExitPlanMode`, choose **Approve** to start implementation, **Decline** to stop, or enter feedback to request changes. Full Access still requires an explicit plan decision. `AskUserQuestion` supports single and multiple choices and free text. If forms are unavailable, the turn is cancelled or the user does not respond within 10 minutes, the adapter cancels the question without granting approval.

В BB и других ACP-клиентах с поддержкой `clientCapabilities.elicitation.form` вопросы появляются в чате. Чтобы перейти от плана к реализации, выберите **Approve**. Для отказа выберите **Decline**. Чтобы попросить доработку, напишите замечания в поле свободного ответа. Подтверждение плана требуется и в Full Access. В вопросах ZCode можно выбрать один или несколько вариантов и написать свой ответ. Если клиент не поддерживает формы, задача остановлена пользователем или за 10 минут нет ответа, адаптер отменяет вопрос без подтверждения.

## Remote ACP / Удалённый ACP

With 0.4.0+ on both ends, run `serve` on the signed-in ZCode machine. Run `connect` as the ACP client's stdio command. Without a subcommand, local stdio works as before.

В версии 0.4.0+ запустите `serve` на машине со входом в ZCode. Команду `connect` укажите в ACP-клиенте для работы через stdin/stdout. Без подкоманды адаптер работает локально.

```sh
# Server / Сервер
zcode-acp serve --workspace . --listen 127.0.0.1:8080

# Client via SSH tunnel / Клиент через SSH-туннель
zcode-acp connect --url ws://127.0.0.1:8080/

# Direct TLS / Прямое подключение по TLS
zcode-acp serve --workspace . --listen 10.0.0.5:8443 --tls-cert chain.pem --tls-key key.pem
zcode-acp connect --url wss://zcode.example.com:8443/
```

Generate a random secret once (e.g. 32 random bytes encoded in hex). Save the same secret outside the project on both machines with owner-only access. In priority order, use `--token-file PATH`, `ZCODE_ACP_TOKEN` or `~/.zcode-bridge/remote.token`. The client sends a bearer token in the WebSocket handshake. Use one JSON-RPC object per text message. Plain WebSockets are loopback-only. The client verifies the TLS certificate. [Token and tunnel setup](https://ichinya.github.io/bb-plugin-zcode/en/configuration.html#remote-acp).

Only trusted operators should have this token. Commands run on the server under its OS account. The starting directory is fixed by the server, without filesystem isolation. Both sides must request `--permission=full` for full access. Client MCP definitions and local file links are unsupported. Each connection owns its sessions. After a disconnect, restart the client and use `session/load` with the saved ID. A request may have already run and is never automatically resent.

Создайте общий случайный токен один раз, например 32 случайных байта в шестнадцатеричной записи. Храните обе копии вне проекта с доступом только для владельца. Порядок поиска — `--token-file PATH`, `ZCODE_ACP_TOKEN`, затем `~/.zcode-bridge/remote.token`. Клиент передаёт токен при подключении. Обычный WebSocket разрешён только на локальном адресе. Для прямого подключения клиент проверяет сертификат TLS. [Настройка токена и туннеля](https://ichinya.github.io/bb-plugin-zcode/ru/configuration.html).

Владелец токена может выполнять команды от имени серверного пользователя. Сервер задаёт начальную папку без изоляции файловой системы. Для полного доступа обе стороны должны указать `--permission=full`. Клиентские MCP и ссылки на локальные файлы недоступны. После обрыва запустите клиент заново и вызовите `session/load` с сохранённым ID. Последний запрос мог выполниться, поэтому адаптер его автоматически не повторяет.

### Discovery and projects / Списки и проекты · 0.4.1+

On the server, register existing directories. The first is the default unless you also set `--workspace` (ID `default`). On the client, use `connect --project api` to pin the connection. A shared token grants access to **all** configured projects. Pinning prevents accidental changes of directory and does not provide isolation.

На сервере укажите существующие папки. По умолчанию открывается первая, при наличии `--workspace` приоритет у неё (ID `default`). На клиенте укажите `connect --project api`, чтобы закрепить проект за подключением. Общий токен даёт доступ ко **всем** проектам. Закрепление защищает от случайного выбора другой папки и не обеспечивает изоляцию.

```sh
zcode-acp serve --project web=/srv/web --project api=/srv/api
```

Client commands print JSON and exit. Команды клиента выводят JSON и завершаются.

```sh
zcode-acp connect --url ws://127.0.0.1:8080/ --list projects
zcode-acp connect --url ws://127.0.0.1:8080/ --list models
zcode-acp connect --url ws://127.0.0.1:8080/ --project api --list sessions
```

For the next page, pass `--cursor VALUE` using the previous `nextCursor`. Для следующей страницы передайте значение `nextCursor` через `--cursor`.

| JSON-RPC | Parameters and result / Параметры и результат |
| --- | --- |
| `initialize` | `agentCapabilities.sessionCapabilities.list` and `agentCapabilities._meta.zcode` |
| [`session/list`](https://agentclientprotocol.com/protocol/v1/session-list) | Optional `cwd`, `cursor`, remote `projectId`. Up to 50 saved adapter sessions per page, newest first. До 50 сохранённых сессий адаптера, сначала последние. Returns `{sessions: [{sessionId, cwd, updatedAt}], nextCursor?}`. |
| `project/list` (`_zcode/project/list`) | Remote only / Только на сервере. `{defaultProjectId, projects: [{projectId, cwd}]}` |
| `model/list` (`_zcode/model/list`) | `{models: [{modelId, name, description}]}` without opening a session / без создания чата. |
| `session/new`, `session/load` | Remote project selection / Выбор проекта на сервере — `"_meta":{"zcode":{"projectId":"api"}}` or `"projectId":"api"`. |

Remote discovery only lists remote sessions in configured directories. Local stdio lists local sessions. A server ignores the client's working directory for new sessions and resumes saved sessions in their original project.

Сервер показывает только удалённые сессии из настроенных папок. Локальный адаптер показывает локальные сессии. Сервер игнорирует путь с компьютера клиента при создании чата и восстанавливает сохранённые сессии в исходном проекте.

### Desktop projects and tasks / Проекты и задачи Desktop · 0.4.2+

Enable **only on a trusted server**. Every token holder can see local project names and paths, task titles, models and statuses, including tasks without a project. The switch is off by default. It also exposes projects added later. With an SSH tunnel, keep the same token setup as above.

Включайте **только на доверенном сервере**. Владелец токена увидит локальные проекты и пути к ним, названия задач, модели и статусы, включая задачи без проекта. По умолчанию доступ выключен. Новые проекты тоже появятся в списке. Токен и SSH-туннель настройте как описано выше.

```sh
# Server / Сервер
zcode-acp serve --desktop-projects

# Client / Клиент
zcode-acp connect --url ws://127.0.0.1:8080/ --list projects
zcode-acp connect --url ws://127.0.0.1:8080/ --list tasks
zcode-acp connect --url ws://127.0.0.1:8080/ --project PROJECT_ID --list sessions
```

Replace `PROJECT_ID` with a returned `projectId`. In BB enter the same value in **Remote project ID**. Use `session/new` for a new ACP task in the project's primary folder. To give it a name, send the following parameters over ACP.

Подставьте полученный `projectId` вместо `PROJECT_ID`. В BB укажите его в поле **ID удалённого проекта**. Команда `session/new` создаёт задачу ACP в основной папке проекта. Для именованной задачи передайте параметры через ACP.

```json
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/client","mcpServers":[],"_meta":{"zcode":{"projectId":"PROJECT_ID","title":"Review tests"}}}}
```

- The adapter reads the selected profile's `.zcode/v2/tasks-index.sqlite` in read-only mode. It ignores remote hosts, archived/deleted tasks and empty placeholders. A missing folder has `available:false`. Manual projects come first. A manual ID for the same folder takes precedence. Without manual projects, the first available Desktop folder is the default.
- `--list tasks` returns Desktop entries only. `--list sessions` also includes resumable ACP sessions. Both support `--cursor`. For `session/list`, set `_meta.zcode.source` to `desktop` or `acp` to filter. Ungrouped tasks appear only without a project filter or pin.
- Check `agentCapabilities._meta.zcode.desktopProjects` and each row's `_meta.zcode.resumable`. Desktop tasks are metadata only. Continue them in Desktop. New ACP tasks keep their own history outside Desktop and do not appear in its sidebar.

Адаптер читает `.zcode/v2/tasks-index.sqlite` выбранного профиля в режиме «только чтение». Он пропускает удалённые компьютеры, архивные, удалённые и пустые записи. У недоступных папок стоит `available:false`. Приоритет у проектов, заданных вручную. Если их нет, по умолчанию используется первая доступная папка Desktop.

Команда `--list tasks` показывает задачи Desktop, а `--list sessions` включает также сессии ACP. Обе поддерживают `--cursor`. Для фильтрации укажите `_meta.zcode.source` со значением `desktop` или `acp`. Задачи без проекта видны только в общем списке.

У задач Desktop стоит `_meta.zcode.resumable:false`. Продолжать их нужно в самом Desktop. Новые задачи ACP хранятся отдельно и не появляются в боковой панели Desktop.

## Local setup / Локальная настройка

Set `ZCODE_NATIVE_USER_MCP=1` to include enabled user MCP servers from the selected profile's `.zcode/cli/config.json` alongside servers supplied by the ACP client. Client names take priority. With an empty client list, ZCode handles discovery itself.

Чтобы подключить включённые MCP-серверы из `.zcode/cli/config.json` выбранного профиля вместе с серверами ACP-клиента, задайте `ZCODE_NATIVE_USER_MCP=1`. При совпадении имён приоритет у клиента. Если список клиента пуст, серверы выбирает сам ZCode.

Set `"isolation": "workspace"` on a trusted server in `mcp.servers` to reuse its connection across sessions in the same workspace and ZCode runtime. This shares server state, including browser tabs. Omit the field for session isolation. Separate runtime processes do not share connections. For duplicate client names the first entry wins.

Чтобы сеансы одной рабочей папки в одном процессе ZCode использовали общее подключение, добавьте `"isolation": "workspace"` в настройки нужного сервера в `mcp.servers`. Состояние сервера, включая вкладки браузера, станет общим. Без этого поля у каждого сеанса своё подключение. Разные процессы ZCode не делят подключения. Если клиент передал несколько серверов с одинаковым именем, адаптер использует первый.

Requires signed-in ZCode Desktop. The adapter automatically uses ZCode's bundled Electron/Node runtime; a separate Node.js installation is optional. A loose CLI without a recognized bundle uses Node.js 24+ from PATH. Rust is needed only when compiling. Windows session ACLs use Windows PowerShell 5.1.

ACP 0.3.2+ reads ZCode 3.18.2 `enc:v2` sign-in through the existing OS credential store, or Desktop's configured secret/secret file. Legacy `enc:v1` remains supported. Desktop files and credential-store entries are never rewritten.

Нужен вход в ZCode Desktop. Адаптер автоматически использует встроенный Electron/Node runtime приложения; отдельная установка Node.js необязательна. Для CLI вне распознанной установки используется Node.js 24+ из PATH. Rust требуется только для сборки. Права на сессии Windows устанавливаются через Windows PowerShell 5.1.

ACP 0.3.2+ читает вход ZCode 3.18.2 в формате `enc:v2` через существующее хранилище ключей ОС либо настроенный в Desktop секрет/файл секрета. Формат `enc:v1` также поддерживается. Файлы Desktop и записи хранилища ключей не перезаписываются.

The `lib/`, `vendor/` and original JS tests are retained as migration references. Production transport, auth, state and quota collection are in `src/`; the BB plugin calls the compiled executable and imports no JS adapter API. `package.json` is a private test harness, not an npm runtime package.

Publishing a GitHub Release (including a prerelease) builds Windows x64, Linux x64 and macOS ARM64/x64 archives and attaches them with SHA-256 checksums to that release. The tag must match `v` + the version in `Cargo.toml`; drafts do not start a build. Re-running the workflow updates the same release assets.

Публикация GitHub Release, включая предварительный релиз, запускает сборки Windows x64, Linux x64 и macOS ARM64/x64. Архивы и SHA-256 прикрепляются к этому же релизу. Тег должен совпадать с `v` + версией в `Cargo.toml`; черновик сборку не запускает. Повторный запуск обновляет вложения того же релиза.

Apache-2.0 · MIT account-flow attribution: [NOTICE](NOTICE), [LICENSES](LICENSES/).
