# Детектив

Браузерная кооперативная игра. Требования находятся в [docs/README.md](docs/README.md),
постоянные инструкции — в [AGENTS.md](AGENTS.md), аудит — в [docs/AUDIT.md](docs/AUDIT.md).

Репозиторий: [vovelio/detective](https://github.com/vovelio/detective).
История, ветки и переход между версиями: [docs/VERSION_CONTROL.md](docs/VERSION_CONTROL.md).

Игра поддерживает совместную доску с рисунками и аннотациями, личные карты и импорт
дел `.detective`. Полная локальная партия проверена в браузере.
[Спецификация интерфейса](docs/UI_SPEC_FINAL.md) · [Управление и тема](docs/FRONTEND.md#управление-доской-и-тема)

Тема выбирается в шапке главной и лобби, а в партии — в меню «Настройки и материалы дела».
Доступны «Светлая», «Тёмная» и «Системная». По умолчанию учитывается настройка системы,
выбор сохраняется в браузере. Удерживайте колёсико мыши для панорамирования доски
с любым инструментом. Вращение колёсика меняет масштаб вокруг указателя.

Обычный запуск игры использует FastAPI и WebSocket v1. Параллельный Rust-сервер
поддерживает локальные HTTP-проверки игровой совместимости.
[Локальный запуск](docs/LOCAL_UI.md) · [Проверка Rust](docs/LOCAL_API.md#локальная-проверка-rust) · [Ход модернизации](docs/PROGRESS.md)
[Игровое ядро](docs/GAME_ENGINE.md) · [API и хранение](docs/API.md)

## Локальный запуск через Docker

Запустите Docker Desktop. Из корня проекта:

```sh
make start        # подготовить настройки при первом запуске, собрать, применить миграции и запустить
make stop         # остановить всё, сохранив базу и загруженные дела
make restart-api  # перезапустить только API
```

Игра: https://localhost:8443 (локальный сертификат может вызвать предупреждение браузера).
Нужны `make` и Python 3.13. Повторный `make start` использует прежние настройки и данные.
Команды используют `.local/docker-test.env` и отдельный Docker-проект
`detective-test-manual`, как в [DOCKER_OPERATIONS.md](docs/DOCKER_OPERATIONS.md).
Нативный запуск через Vite использует другую базу; комнаты автоматически не переносятся.

## Локальная проверка (macOS / Linux)

Нужны Python 3.13.3, Node 24.15.0 и npm 11.12.1.

```sh
python3 -m venv .venv
.venv/bin/python -m pip install -r requirements-dev.lock
.venv/bin/python -m pip install --no-build-isolation --no-deps -e .
export PYTHONPATH="$PWD/backend"
# Для полной проверки задайте TEST_DATABASE_URL: см. docs/LOCAL_API.md
.venv/bin/pytest -q
.venv/bin/ruff check backend tests infra
.venv/bin/ruff format --check backend tests infra
.venv/bin/mypy backend
cd frontend
npm ci
npm run check
npm test
npm run lint
npm run build
```

Проверка пакета из корня, без вывода содержимого сценария:

```sh
.venv/bin/python -m detective.scenarios docs/examples/demo-case.detective
```

Схема в `docs/schema/` — контракт; идентичная копия внутри Python-пакета позволяет
проверять сценарии независимо от текущего каталога. Тест запрещает их расхождение.
После изменения зависимостей обновлять `requirements-dev.lock` через `pip freeze --exclude detective`.
Без TEST_DATABASE_URL интеграционные тесты явно пропускаются.
Для браузерного теста задайте DETECTIVE_CHROME_BIN (см. LOCAL_API.md).
[Импорт через лобби](docs/IMPORT_GUIDE.md) · [Docker, HTTPS и VPS](docs/DEPLOYMENT.md) ·
[Backup и restore](docs/DOCKER_OPERATIONS.md) · [Защита и хранение данных](docs/PRODUCTION_SECURITY.md)

Полная пользовательская приёмка требует партии на VPS с релизным делом.
