# orch

Orquestador de agentes de código locales, orientado a una TUI manejada desde el teclado. El alcance y las fases están en [PLAN.md](PLAN.md).

**Estado: fase 4 en curso.** La TUI guarda, restaura y permite eliminar sesiones de Codex y agy/Gemini. El encabezado muestra el estado Git del proyecto seleccionado. Quedan la configuración TOML, Claude y la validación de los tres proveedores. Ver el [plan de fase 4](PLAN.md#fase-4--persistencia-configuración-y-claude).

## Requisitos

- Linux.
- Instalá y autenticá por separado los proveedores que quieras usar. Orch busca `codex` y `agy` en el `PATH`. Podés indicar otras rutas con `--codex-bin` y `--agy-bin`.
- Para la TUI de agy, usá una versión que admita `agy acp` y `--gemini-dir`. La reanudación de sesiones se verificó con agy 1.5.29 y Codex 0.177.4. Para los smoke tests headless se verificaron Codex 0.172.0 y agy 1.5.17.

## Compilar e instalar

Para compilar desde el código fuente, necesitás Rust y Cargo **1.100 o posterior**. `Cargo.lock` fija las dependencias del binario. Si usás rustup, podés instalar el toolchain de CI con `rustup toolchain install 1.100.0` y usar `cargo +1.100.0` en los comandos de abajo.

Cloná el repositorio y compilá el binario optimizado.

```sh
git clone https://github.com/amengual-ln/orch.git
cd orch
cargo build --release --locked
./target/release/orch --version
```

Instalá el comando con Cargo desde la raíz del repositorio.

```sh
cargo install --path . --locked
orch --version
```

Si tu terminal no encuentra `orch`, agregá al `PATH` el directorio `bin` de la instalación de Cargo. Por defecto es `$HOME/.cargo/bin`. [Referencia de cargo install](https://doc.rust-lang.org/cargo/commands/cargo-install.html)

### Binario de GitHub Releases

Si una versión ofrece un binario en [GitHub Releases](https://github.com/amengual-ln/orch/releases), descargá el que corresponda a tu arquitectura de Linux. Desde el directorio donde descargaste o extrajiste el ejecutable `orch`, instalalo en un directorio de tu usuario.

```sh
install -Dm755 ./orch "$HOME/.local/bin/orch"
"$HOME/.local/bin/orch" --version
```

Agregá `$HOME/.local/bin` al `PATH` para usar el comando `orch`. Una descarga que diga **Source code** contiene el código fuente y se compila con los pasos de arriba. [Cómo funcionan las releases de GitHub](https://docs.github.com/en/repositories/releasing-projects-on-github/about-releases)

## Usar la TUI

Ejecutá `orch` desde el directorio donde querés guardar los logs y las sesiones de Orch. Ese directorio aparece como valor inicial en el formulario. `--cwd <ruta>` permite elegir otro valor inicial.

Durante el desarrollo, podés arrancar la TUI desde el repositorio.

```sh
cargo run --locked
```

Por ahora, Orch toma las rutas de los ejecutables de `--codex-bin` y `--agy-bin` (por defecto, `codex` y `agy` en el `PATH`). `--timeout-secs` limita la inactividad de cada turno a 120 segundos por defecto. Admite valores entre 1 y 86400. Orch todavía no lee `~/.config/orch/config.toml`.

Presioná **Ctrl+n** para crear una sesión. Elegí Codex o agy con las flechas ←/→. Usá **↑/↓** o **Tab** para recorrer los campos y **Enter** para crearla. Si dejás vacío el modelo, se usa el predeterminado del proveedor. Si dejás el alias vacío, Orch genera uno con el directorio, el proveedor y un sufijo corto, por ejemplo `tuiharnes-codex-3bf56ad2`. **Ctrl+u** borra el campo de texto activo. Los directorios pueden coincidir; la TUI indica cuándo comparten el mismo cwd.

| Tecla | Acción |
| --- | --- |
| `Enter` | Enviar el mensaje o agregarlo a la cola de la sesión si hay un turno activo |
| `←` / `→` / `↑` / `↓` | Mover el cursor dentro del borrador |
| `Shift+Enter` o `Ctrl+j` | Insertar un salto de línea |
| `Alt+↑` / `Alt+↓` | Cambiar de sesión y conservar el borrador y el scroll |
| `PgUp` / `PgDn` | Desplazar el historial |
| `Esc` | Cancelar el turno activo de esa sesión |
| `Ctrl+n` | Crear una sesión |
| `Ctrl+d` | Eliminar del disco la sesión seleccionada, con confirmación |
| `Alt+q` o `Ctrl+c` | Cerrar Orch y restaurar la terminal |

Mientras el agente trabaja, cada `Enter` agrega el mensaje a la cola de esa sesión y deja libre el campo para seguir escribiendo. «En cola» indica cuántos mensajes esperan. Cuando el turno termina con éxito, Orch los envía juntos, en orden y separados por una línea en blanco, aunque estés en otra sesión. Si el lote superaría los 64 KiB, el último mensaje queda en el campo.

Si el turno falla o pulsás `Esc`, la cola vuelve al principio del borrador aunque el proveedor alcance a terminar con éxito. Si los textos juntos superan 64 KiB, Orch los conserva como borradores separados. «Más borradores» indica que hay otro detrás. Enviá el primero con `Enter` o descartalo con `Ctrl+u` para ver el siguiente.

Si hay una cola, un envío pendiente de aceptación o varios borradores en una sesión, `Alt+q` o `Ctrl+c` devuelve las colas a sus borradores y pide confirmación. Orch espera a que el controlador acepte o rechace los envíos en curso. Pulsá `y` para salir y descartar los borradores o `Esc` para volver. Las colas y los borradores solo viven en memoria y se pierden al cerrar o si el proceso se interrumpe.

El campo de mensaje queda listo para escribir. Tus mensajes tienen un fondo distinto y el indicador «Respondiendo» se mantiene al pie del chat aunque recorras el historial. Cuando el turno termina con éxito, la última respuesta aparece en negrita. `Shift+Enter` requiere una terminal que distinga esa combinación. Usá `Ctrl+j` en terminales que mandan la misma tecla que `Enter`.

El trackpad y la rueda desplazan el historial. Arrastrá con el botón izquierdo sobre el historial para seleccionar texto. Al soltar, Orch envía la selección al portapapeles mediante OSC 52, si la terminal lo admite.

El encabezado muestra el modelo solicitado o informado por el proveedor. Codex registra el modelo y, cuando está disponible, el esfuerzo en los metadatos locales del turno. En agy, Orch muestra el modelo informado por ACP durante el turno.

Si el directorio de la sesión seleccionada pertenece a un repositorio Git, el encabezado muestra su rama y un resumen de los cambios y las entradas sin seguimiento. También indica cuándo `HEAD` está separado. Orch consulta el estado en segundo plano al elegir la sesión y lo actualiza periódicamente. Git debe estar disponible en el `PATH`. [Referencia de git status](https://git-scm.com/docs/git-status)

En agy, las respuestas aparecen a medida que llegan y el historial muestra qué herramienta está en curso, cuál terminó y cuál falló. El panel de permisos aparece debajo del historial. **y** permite la acción una vez, **n** la deniega y **Esc** cancela el turno. Para una lectura verificada del proyecto, **a** permite esa lectura y las siguientes de la sesión, aunque cambies de turno. Escrituras y comandos siguen requiriendo una decisión por acción. **PgUp** y **PgDn** recorren los detalles largos.

Orch ejecuta `agy acp --sandbox` con un perfil privado por sesión bajo `.orch/sessions/`. agy usa ese perfil para conservar el estado de la conversación. En cada turno, Orch aplica permisos estrictos, conserva las reglas de consulta y denegación y quita las autorizaciones automáticas de la configuración copiada. Al decidir cada lectura, Orch comprueba las rutas canónicas y deniega las que salen del proyecto, incluida una lectura a través de un enlace simbólico. La skill integrada `agy-customizations/SKILL.md` se permite automáticamente en la ubicación exacta del perfil que creó Orch. La apertura posterior y los comandos aprobados se rigen por el sandbox de agy. [Protocolo ACP](https://antigravity.google/docs/cli/acp)

### Guardar y reanudar sesiones

La TUI guarda los mensajes, las respuestas, la actividad y los metadatos de cada sesión en archivos privados bajo `.orch/sessions/` en el directorio desde el que arrancaste Orch. Volvé a arrancar desde el mismo directorio para recuperar las sesiones. Una instancia de la TUI tiene acceso exclusivo a ese almacén.

Si Orch se cerró durante un turno, al reiniciar verás el historial guardado y el turno marcado como interrumpido. Enviá un mensaje para reanudar la conversación con el proveedor. Si el proveedor ya no puede recuperarla, el error queda visible en el historial. Los borradores, el scroll y las autorizaciones de lectura de agy se reinician con la TUI.

Para eliminar la sesión seleccionada, presioná **Ctrl+d** y confirmá con **y**. **Esc** vuelve a la conversación. Si hay un turno activo, podés cancelarlo con **Esc** desde la conversación o esperar a que termine. La eliminación borra el historial de Orch y, para agy, también su perfil local. Los datos que conserve el proveedor se gestionan desde ese proveedor.

El almacén puede contener información sensible de los proyectos que usás. Los journals tienen una cabecera con versión y registros JSONL por turno y evento. Orch puede recuperar una última línea sin terminar. Si encuentra una línea completa inválida o una versión que desconoce, informa qué archivo falló. Una lectura de un archivo del almacén solicitada por agy requiere aprobación individual, incluso si activaste las lecturas del proyecto.

Los logs operativos van a `.orch/orch.log` desde el cwd de arranque. La CLI headless de `--smoke-test` sigue disponible y usa sesiones en memoria.

## Compilar y verificar

Para las pruebas offline necesitás Python 3 con su biblioteca estándar. Con rustup podés preparar el toolchain y los componentes que usa CI.

```sh
rustup toolchain install 1.100.0 --component rustfmt,clippy,llvm-tools-preview
```

```sh
cargo check --locked
cargo test --locked
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
```

Los tests usan fixtures y procesos falsos, sin invocar modelos ni consumir cuota. La primera descarga de dependencias necesita acceso a crates.io; después pueden ejecutarse con `--offline`.

Las reglas permanentes están en [AGENTS.md](AGENTS.md). CI exige **90% de cobertura de líneas de producción** y pruebas de los flujos críticos; no se excluyen módulos de `src/` para subir el porcentaje. Se excluye del cálculo únicamente `tests/`.

```sh
rustup component add llvm-tools-preview
cargo install cargo-llvm-cov --locked --version 0.9.2
cargo llvm-cov --locked --all-targets --ignore-filename-regex '(^|/)tests/' --fail-under-lines 90
```

El 17 de diciembre de 2026 pasaron **41 pruebas offline** en Linux con **93,71% de cobertura** (3339 de 3563 líneas de producción, commit `726ffb5`). Las pruebas de pseudoterminal cubren la recuperación de turnos interrumpidos, la eliminación de sesiones, la actualización del estado Git, los permisos de agy, la navegación, el borrador, el desplazamiento, la cancelación selectiva, el cambio de tamaño y la restauración de la terminal.

[El workflow](.github/workflows/ci.yml) prepara Rust 1.100.0 y ejecuta formato, check, Clippy, tests y el umbral de cobertura en pushes y pull requests. Los resultados de cada ejecución remota se consultan en GitHub Actions y en el PR correspondiente.


La prueba de SIGINT/SIGTERM de la CLI pasó en el host Linux y falló en el entorno restringido de las herramientas de esta sesión: Tokio no notificó esas señales al monitor allí. No se omitió la prueba ni se relajaron sus comprobaciones; la suite completa se verificó en el host. Un entorno de ejecución debe permitir señales entre los procesos de prueba.

## Smoke tests reales

Desde el directorio donde querés guardar los logs de orch:

```sh
cargo run --locked -- --smoke-test codex --cwd /ruta/al/proyecto
```

Opciones adicionales:

```sh
cargo run --locked -- --smoke-test codex \
  --cwd /ruta/al/proyecto --timeout-secs 120 --codex-bin /ruta/al/codex
```

Para agy, usá un CLI autenticado y un modelo disponible en tu cuenta.

```sh
cargo run --locked -- --smoke-test agy --model gemini-3.8-flash-low --cwd /ruta/al/proyecto
```

`--agy-bin` permite elegir otra instalación. orch repite el modelo en ambos turnos y reanuda con `--conversation <id>`. Usa `--print`, `--output-format stream-json`, `--mode plan`, `--sandbox` y `toolPermission: strict`. El runner verifica el ID, el modelo, el cwd y el modo de permisos declarados por `agy`. El aislamiento efectivo de su sandbox y la política de ediciones quedan pendientes de verificación.

Para verificar el controlador, creá dos directorios y ejecutá las dos sesiones en paralelo:

```sh
prueba=$(mktemp -d)
mkdir "$prueba/codex" "$prueba/agy"
cargo run --locked -- --smoke-test concurrent \
  --cwd "$prueba/codex" --agy-cwd "$prueba/agy" --model gemini-3.8-flash-low
```

Cada sesión del smoke test hace dos llamadas reales y puede consumir cuota:

1. Abre una conversación, pide recordar un marcador único y responder `OK`.
2. Reanuda por el ID explícito y pide recuperar el marcador, sin incluirlo en el segundo prompt.

Ambos runners usan `Command::current_dir`, argumentos separados y stdin cerrado. Codex usa sandbox `read-only`, aprobaciones `never` y `--ignore-user-config`. No se usan `--last`, `--ephemeral` ni bypass. Esta opción omite la configuración de usuario de Codex, pero no elimina todas las instrucciones que pueda cargar por otras vías; la autenticación sigue siendo la del CLI.

El timeout mide la inactividad de cada turno, 120 segundos por defecto, y admite valores entre 1 y 86400. Los mensajes y la actividad reconocida del proveedor renuevan el plazo. Si agy solicita un permiso en la TUI, el reloj se pausa hasta que respondas y vuelve a iniciar con el plazo completo. Los avances de agy y los resúmenes y comandos de Codex aparecen en la conversación a medida que llegan. `--codex-bin` permite elegir otra instalación del ejecutable; no interpreta comandos de shell.

## Eventos y resultados

stdout contiene JSONL normalizado. Cada evento tiene `session_id`, `turn_id` y `event`. Los eventos implementados son `turn_started`, `session_initialized`, `text_delta`, `progress_delta`, `activity`, `message_completed`, `turn_completed`, `turn_failed` y `turn_cancelled`.

Los mensajes completos son contenido de conversación; `turn_completed.final_text` consolida el resultado y no es otro mensaje para agregar al historial. El runner headless de agy emite `text_delta` con el índice del paso como `message_id`, incluido el fragmento que llega con `DONE`. Si el resultado trae texto y el turno carece de deltas, orch emite un `message_completed`. En ambos casos `final_text` contiene el `result.response` consolidado. Los deltas tienen un límite acumulado de 4 MiB. En la TUI, ACP normaliza los fragmentos de respuesta y la actividad de herramientas. El proceso se inicia por turno y reanuda la conversación identificada por ACP.

El runner confirma fin de protocolo, identidad de la conversación y exit code 0 antes de emitir `turn_completed`. Emite un único resultado terminal por turno aceptado. La CLI además verifica las respuestas del smoke test: un turno del proveedor puede completarse correctamente pero fallar la comprobación de `OK` o del marcador, en cuyo caso la CLI sale con error.

- Exit code 0: ambos turnos y la comprobación de continuidad pasaron.
- Exit code 1: configuración, lanzamiento, proveedor, protocolo, timeout o comprobación del smoke test fallidos.
- Exit code 130: cancelación por Ctrl+C o SIGTERM, tras limpiar la ejecución controlada.
- Los errores de argumentos los informa clap con exit code 2.

Los diagnósticos de la CLI van a stderr; los logs operativos se escriben en `.orch/orch.log` **relativo al cwd de arranque de orch**, no al proyecto de la sesión. Los logs no guardan prompts ni líneas crudas del proveedor. Los archivos nuevos de log tienen permisos 0600 y el directorio nuevo 0700; ambos están ignorados por Git junto con `target/`.

## Control de sesiones

`Sessions` valida alias únicos y directorios de trabajo accesibles. Cada sesión acepta un turno activo. `send_turn` devuelve `Busy` si ya hay uno en ejecución o cancelación. `cancel` afecta a esa sesión y conserva el ID del proveedor. Tras un fallo, el próximo turno explícito vuelve a usar ese ID. `shutdown` señala todas las sesiones y espera su cierre bajo un plazo común de cinco segundos.

Cada sesión conserva el historial en memoria, incluidos los prompts, los eventos y el resultado terminal por turno. Las notificaciones de cambio pueden agruparse y el lector puede recuperar los eventos desde el historial. Los límites son 64 KiB por prompt, 8 MiB de eventos de contenido por turno y un presupuesto de 32 MiB por sesión. El controlador reserva espacio para el resultado terminal antes de aceptar un turno.

## Procesos y límites actuales

stdout y stderr se drenan concurrentemente. Se limitan las líneas stdout a 1 MiB, el texto/IDs de mensajes acumulados a 4 MiB y el diagnóstico stderr retenido a los últimos 16 KiB de bytes. JSON inválido, UTF-8 inválido y eventos desconocidos no causan panic ni prueban éxito. Un stream sin fin válido falla o vence por timeout.

Cada ejecución tiene grupo de procesos propio. Cancelación y timeout envían SIGINT, conceden 300 ms de gracia, escalan a SIGKILL y recolectan al hijo directo. También se termina el grupo restante al salir normalmente el líder. El apagado incluye límites para recolección y drenaje de pipes. La guarda de grupo y `kill_on_drop` sirven de respaldo si se descarta el futuro.

La garantía cubre procesos del grupo controlado. Descendientes que se desacoplen quedan fuera; tampoco se promete recolectar nietos como hijos propios. Los tests comprueban que el hijo directo ya fue recolectado y que los descendientes controlados no siguen ejecutándose, admitiendo un zombi a cargo de su nuevo padre.

El parser Codex de 1B se centra en conversación, mensajes completos y cierre de turno; requiere al menos un mensaje del agente para un turno satisfactorio. Todavía no normaliza actividad de herramientas o deltas de Codex, ni habilita ediciones. Los errores de proveedor usados en tests son sintéticos donde no había captura real de ese esquema.

## Evidencia de las fases iniciales

| Verificación | Resultado |
| --- | --- |
| 1A, Codex 0.172.0 (2026-11-25) | Dos turnos reales con mismo `thread_id`, marcador recuperado y exit code 0. |
| 1A-agy, agy 1.5.17 (2026-11-26) | Gemini `gemini-3.8-flash-low`: reanudación por ID y dos turnos en un proceso vivo, deltas reales y errores controlados. |
| 1B, runner Rust (2026-11-26) | Smoke real de dos turnos con exit code 0 e ID conservado; cwd de ambos procesos comprobado mediante `/proc`. |
| Verificación 1B | Pasaron `cargo check`, ocho tests offline iniciales en el host, rustfmt y Clippy. |
| 1C, runners Rust (2026-11-27) | Smoke real de dos turnos por proveedor con exit code 0, ID conservado y marcador recuperado. Se verificó el cwd de los cuatro procesos mediante `/proc`. agy confirmó `gemini-3.8-flash-low` y permisos `strict`. |

Detalles y comandos directos de los proveedores: [fixtures Codex](tests/fixtures/codex-0.172.0/README.md) y [fixtures agy/Gemini](tests/fixtures/agy-1.5.17/README.md). Las capturas de 1A son históricas; las notas de ausencia de proyecto Rust describen ese momento.

## Protocolo agy/Gemini

`agy` identifica el ejecutable/protocolo; Gemini es el modelo seleccionado para esa sesión. `agy models` devolvió las variantes Flash `high`, `medium` y `low`, entre otras; solo se probó `gemini-3.8-flash-low`. No se debe asumir disponibilidad futura ni hacer fallback silencioso.

| Aspecto | Codex 0.172.0 | agy 1.5.17 / Gemini probado |
| --- | --- | --- |
| Primer proceso | `exec --json` | `--print ... --output-format stream-json` |
| Reanudación explícita | `exec resume <thread_id>` | `--conversation <conversation_id>` |
| Discriminante JSONL | `type` | `event` |
| Texto observado | `item.completed` con mensaje completo | `step_update.text_delta`, incluso el último `DONE` |
| Resultado | `turn.completed`, texto en mensajes previos | `result.status` y `result.response` consolidado |
| Proceso vivo con varios turnos | No probado | Verificado con `--input-format stream-json` |
| Permisos probados | Sandbox solicitado `read-only`, aprobaciones `never` | `strict`; rechazo headless de un comando inocuo confirmado |

En agy se observó `SUCCESS` y exit code 0 con una herramienta denegada y `denied_actions`. El runner emite `turn_failed` con `kind: permission` y conserva los deltas ya emitidos y el diagnóstico. Esta conducta también se describe en el [modo headless oficial](https://antigravity.google/docs/cli/headless/). Su flag `--sandbox` no es una equivalencia probada del `read-only` de Codex. Además, `--disable-slash-commands` anula `--mode plan` con un warning; las capturas principales evitan combinarlos.

orch usa un proceso por turno con reanudación explícita para ambos proveedores. El primer intento real venció durante el primer turno de ambos proveedores. agy informó `trajectory not found` y se observó un proceso que seguía vivo en otro grupo al finalizar orch. La repetición pasó con ambos proveedores. El runner limpió los grupos propios y el proceso desacoplado quedó a cargo de agy.

## Repositorio

`origin` está configurado como `https://github.com/amengual-ln/orch.git`, con `main` como rama predeterminada. Se creó un commit base vacío para inicializarla antes de activar las protecciones; el proyecto se publica mediante una rama y PR.

`main` exige PR y el check `quality` de GitHub Actions en verde, con la rama actualizada respecto de `main`. No requiere aprobaciones de otras personas; el autor puede mergear su propio PR cuando pasa CI. No hay excepciones de bypass, tampoco para el administrador; force-push y borrado están bloqueados.

La configuración versionada está en [main-ruleset.json](.github/main-ruleset.json). Editar el archivo no cambia GitHub automáticamente: hay que aplicar y verificar la regla remota. Las instrucciones permanentes están en [AGENTS.md](AGENTS.md).
