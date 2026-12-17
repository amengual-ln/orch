# PLAN.md — Orquestador TUI keyboard-driven (`orch`)

## 1. Objetivo y alcance inicial

Construir `orch`, una CLI/TUI escrita en Rust para lanzar y gestionar sesiones concurrentes de agentes de código locales desde el teclado, con navegación modal estilo Vim/tmux.

La primera versión usable debe permitir crear sesiones Codex y agy/Gemini con distintos directorios de trabajo, enviar y reanudar turnos, ver respuestas, alternar entre sesiones y cancelar ejecuciones sin bloquear la interfaz. El flujo de aceptación incluye una sesión de cada proveedor en paralelo.

El orden de trabajo es: validar los protocolos reales, implementar primero Codex y luego agy/Gemini, controlar correctamente sus procesos y turnos, y probar la ergonomía de una TUI mínima. Después se incorporarán Claude, persistencia y comunicación entre sesiones. MCP, memoria global, skills e imágenes siguen en el horizonte, pero no bloquean el primer flujo usable.

Plataforma inicial: Linux. La compatibilidad con otros sistemas se abordará cuando exista un flujo probado; en particular, no asumir que la gestión de procesos es portable.

## 2. Decisiones para las bases

### Dependencias y estructura

- Rust estable: edición 2024, versión mínima verificada 1.100. `Cargo.lock` fija las dependencias del binario.
- `tokio` para procesos, IO, canales, señales y timeout; habilitar solo las features utilizadas. `nix` para señalizar grupos de procesos Linux sin introducir bloques unsafe propios.
- `serde` + `serde_json` para los eventos JSONL del proveedor y los eventos internos.
- `clap` para argumentos y `anyhow` para errores del binario. Agregar errores tipados donde el controlador necesite distinguirlos; no sumar bibliotecas por anticipado.
- `tracing` + `tracing-subscriber` para diagnóstico en archivo, separado de la salida visible.
- `ratatui` + `crossterm` al empezar la TUI.
- Agregar configuración TOML, SQLite, SDK MCP y soporte de imágenes en sus respectivas fases.

Estructura inicial orientativa; crear archivos a medida que hagan falta:

```text
Cargo.toml
PLAN.md
README.md
src/
├── main.rs          # CLI, smoke test y apagado
├── events.rs        # Contrato de eventos
├── codex.rs         # Comandos y traducción del protocolo Codex
├── process.rs       # IO, timeout, cancelación y recolección del proceso
├── session.rs       # Estado y controlador por sesión; fase 2
└── tui/             # Estado, teclas y renderizado; fase 3
tests/
└── fixtures/        # Salidas JSONL anonimizadas y versión del proveedor
```

No introducir un trait `AgentRunner` ni una jerarquía de adaptadores hasta integrar agy en 1C. Agregar entonces `agy.rs` y extraer solo el contrato que ambos necesitan. El contrato de eventos y el control de procesos deben poder reutilizarse sin anticipar todas las diferencias entre CLIs.

### Sesiones y turnos

- Separar el identificador interno de sesión del identificador de conversación del proveedor.
- Cada sesión tiene proveedor, modelo seleccionado (opcional si se usa el default del CLI), alias único dentro de la instancia de orch, cwd absoluto validado, estado, historial e identificador del proveedor cuando esté disponible. `agy` identifica el ejecutable/protocolo; Gemini identifica la familia del modelo elegido, no otro tipo de runner.
- Cada turno tiene un identificador propio y conserva su prompt, resultado y motivo de terminación.
- Estados de sesión iniciales: `Idle`, `Running`, `Cancelling`, `Error`, `Closed`. Una cancelación confirmada vuelve a `Idle`; un fallo queda visible y permite intentar otro turno explícitamente.
- Un controlador por sesión es el único responsable de iniciar turnos y modificar su estado. Recibe comandos mediante un canal acotado y permite como máximo un turno activo.
- Un nuevo envío mientras la sesión está ocupada devuelve `busy`; inicialmente no hay cola de prompts ni reintentos automáticos.
- El store es una vista del estado, no otro ejecutor. Nunca mantener un lock mientras se espera al proveedor, un proceso o una consulta entre sesiones.
- Usar canales acotados. Los eventos de control y terminación no se descartan; la UI puede agrupar renderizados y recibir snapshots. Evitar que un suscriptor lento pierda el resultado por depender de un `broadcast` sin recuperación.

### Contrato de eventos

Cada evento lleva `session_id` y `turn_id`. El controlador genera `TurnStarted` y exactamente un resultado terminal por turno aceptado:

- `SessionInitialized { provider_session_id }`: conversación identificada por el proveedor.
- `TextDelta { text }`: contenido incremental cuando el proveedor realmente lo emite.
- `MessageCompleted { message_id, text }`: mensaje completo; no implica que terminó el turno.
- `ToolExecution { tool_name, summary, status }`: actividad visible de herramientas, incluyendo fallo o permiso denegado; no confundir un intento con una ejecución exitosa.
- `TurnCompleted { final_text }`: resultado satisfactorio confirmado.
- `TurnFailed { kind, message }`: fallo de proveedor, proceso, protocolo, timeout o permisos.
- `TurnCancelled`: cancelación confirmada tras finalizar la ejecución controlada.

Los nombres y campos concretos se ajustarán a las muestras de la fase 1. No inventar streaming si solo hay mensajes completos. Definir cómo un mensaje completo reemplaza sus deltas para no mostrar texto duplicado; `final_text` representa el resultado consolidado, no otro mensaje agregado al historial.

Un mensaje del agente, EOF o exit code 0 por sí solos no prueban éxito. Para el runner Codex por invocación, confirmar el fin satisfactorio del protocolo y la salida correcta del proceso antes de publicar `TurnCompleted`. EOF sin cierre válido, errores del proveedor y códigos de salida no exitosos producen fallo. Resolver carreras entre fin y cancelación en el controlador para emitir un único resultado terminal.

Para agy, usar `result.status` y revisar también `result.denied_actions`: se observó `SUCCESS` con exit code 0 y una herramienta denegada. En el MVP, un resultado con acciones denegadas se normaliza como `TurnFailed` de permisos, conservando texto parcial y diagnóstico; no reportar la tarea como realizada. Los deltas de `step_update` y el texto completo de `result.response` no se concatenan entre sí.

Decisión inicial: un proceso por turno en ambos runners; agy reanuda con `--conversation <id>`. Se verificaron dos turnos en un proceso agy mediante stdin JSONL, pero esa optimización queda fuera del MVP. Si se incorpora, `result` termina el turno sin terminar el proceso: no esperar exit code por cada turno vivo y tratar el cierre inesperado como fallo de la sesión.

### Procesos, cwd y permisos

- Lanzar ejecutables con argumentos separados, sin construir comandos de shell a partir de prompts o rutas.
- Cada lanzamiento y reanudación usa `Command::current_dir` con el cwd de su sesión. Nunca cambiar el directorio global de orch.
- Dos sesiones con el mismo cwd comparten archivos y pueden interferirse. Mostrar esta condición; worktrees y aislamiento automático quedan fuera del MVP.
- Leer stdout y stderr concurrentemente hasta su cierre. stdout contiene el protocolo; stderr aporta diagnóstico y no se interpreta como JSONL.
- Limitar tamaños de líneas y buffers de diagnóstico. Ignorar eventos desconocidos y registrar líneas inválidas sin panic; un stream que nunca completa válidamente termina por fallo o timeout.
- En Linux, controlar cada ejecución con un grupo de procesos propio: señal de interrupción, plazo de gracia, terminación forzada si es necesaria y `wait` para recolectar el hijo directo. Verificar también descendientes del grupo; `kill_on_drop` es un respaldo, no toda la estrategia. Procesos que se desacoplen del grupo quedan fuera de esa garantía y deben documentarse.
- Timeout de inactividad por turno. Los mensajes y la actividad reconocida renuevan el plazo. El reloj se pausa durante las solicitudes interactivas de permisos y vuelve a iniciar al responder. Al vencer, detener y recolectar la ejecución antes de reportar el fallo. Ctrl+C y cierre de la TUI usan la misma ruta de apagado.
- Los smoke tests iniciales son de solo lectura. Antes de habilitar ediciones, definir y verificar una política explícita de sandbox/permisos para lanzamiento y reanudación; no asumir que ambos aceptan las mismas opciones.
- En el MVP headless no habrá un diálogo de aprobaciones propio: usar una política no interactiva soportada por el proveedor que rechace lo no autorizado y mostrar ese rechazo como fallo accionable. No activar bypass de permisos para hacer pasar una prueba. Si una versión no permite esta política, documentar la limitación antes de habilitar ediciones.

### Deuda técnica de acceso a archivos y recursos compartidos

- [ ] Habilitar y verificar por proveedor la lectura de archivos dentro del proyecto elegido para cada sesión, tanto al iniciarla como al reanudarla. La política debe acotar las rutas al proyecto, contemplar symlinks y mantener permisos separados para escritura y ejecución de comandos. La regresión de agy debe cubrir la lectura de `PLAN.md`, que hoy se deniega en modo estricto.
  - La TUI de agy usa ACP y aplica permisos estrictos en un perfil privado por sesión. Desde una solicitud de lectura verificada se pueden autorizar las lecturas del proyecto durante esa sesión, incluso al reanudar. Orch comprueba las rutas canónicas de cada solicitud y sólo autoriza automáticamente la skill integrada `agy-customizations/SKILL.md` desde su ubicación exacta en ese perfil. El runner headless conserva su política. La apertura posterior pertenece a agy.
- [ ] Dar a los agentes acceso al contexto, las skills y la configuración compartida que corresponda a su sesión. Definir qué recursos puede consultar cada agente, cómo se entregan y qué precedencia tiene la configuración del proyecto. Verificar el acceso al iniciar y al reanudar en cada proveedor, junto con las integraciones de las fases 5 y 6.

## 3. Fases iniciales

### Fase 1 — Pruebas verticales headless: Codex y agy/Gemini

Objetivo: comprobar continuidad de conversación, eventos reales y ciclo de vida de procesos antes de construir la TUI.

#### 1A. Verificar el entorno y el contrato real

- [x] Comprobar `rustc`, `cargo` y `codex`; documentar versiones y requisitos en README.
- [x] Verificar los `--help` de `codex exec` y `codex exec resume`, incluyendo permisos, cwd y JSONL. Las invocaciones verificadas para 0.172.0 están en README.
- [x] Capturar una conversación de dos turnos de solo lectura: el primero recibe un marcador y el segundo debe recordarlo sin reenviarlo en el prompt.
- [x] Guardar fixtures anonimizadas y documentar qué eventos identifican conversación, mensajes, fin satisfactorio y errores. No guardar credenciales ni contenido privado.

Resultado 1A (2026-11-25): Codex 0.172.0 completó ambos turnos con el mismo `thread_id`, recuperó el marcador sin repetirlo en el segundo prompt y terminó con exit code 0 en ambos procesos. Ver [README](README.md) y [fixtures](tests/fixtures/codex-0.172.0/README.md). El entorno restringido impedía escribir el estado local del CLI; las capturas satisfactorias se obtuvieron con acceso al host autorizado y sandbox del agente solicitado como `read-only`, aprobaciones `never` y sin herramientas. Se capturaron errores previos al turno; el esquema de errores durante un turno y la aplicación de permisos con herramientas siguen pendientes. `cargo` y `rustc` no aparecen en el PATH examinado. No se creó el proyecto Rust ni se instaló el toolchain.

Observación del análisis inicial: `claude` y `codex` estaban en el PATH; `agy`, `cargo` y `rustc` no. Revalidar antes de trabajar: es un dato del entorno, no una restricción del proyecto.

#### 1A-agy. Verificar el segundo protocolo antes de implementar

- [x] Verificar agy, su ayuda, selección de modelo y requisitos de ejecución.
- [x] Consultar `agy models` y fijar un Gemini disponible para las pruebas: `gemini-3.8-flash-low` en agy 1.5.17.
- [x] Capturar un turno y su reanudación por `conversation_id`, recuperando un marcador sin reenviarlo en el segundo prompt.
- [x] Verificar dos turnos en un proceso vivo con stdin JSONL y flush; enviar el segundo después del primer `result` y cerrar stdin al terminar.
- [x] Capturar errores por modelo inexistente y bloque de entrada no admitido, y un rechazo real de permisos en headless.
- [x] Guardar fixtures anonimizadas, diferencias con Codex y límites de permisos/sandbox.

Resultado (2026-11-26): agy 1.5.17 ejecutó Gemini con `permission_mode: strict`. La reanudación mantuvo el ID y el marcador; el proceso persistente emitió dos resultados y siguió vivo hasta cerrar stdin. Se observaron deltas reales, `result.status: ERROR` y `SUCCESS` con `denied_actions` ante una herramienta denegada. `--disable-slash-commands` anula `--mode plan` con un warning; las capturas principales evitan esa combinación. Ver [fixtures agy](tests/fixtures/agy-1.5.17/README.md). El aislamiento OS efectivo de `--sandbox`, cancelación y descendientes siguen pendientes; no equiparar el modo plan con sandbox read-only. No se creó proyecto Rust.

#### 1B. Implementar el mínimo ejecutable con Codex

- [x] Inicializar Cargo con las dependencias necesarias para esta fase.
- [x] Implementar el parser Codex como traducción testeable, separado del lanzamiento de procesos.
- [x] Implementar `--smoke-test codex --cwd <ruta>`: ejecutar los dos turnos de continuidad, imprimir eventos normalizados y devolver exit code no cero ante fallo.
- [x] Validar el cwd antes del lanzamiento y reutilizar el identificador del proveedor al reanudar. No elegir automáticamente la conversación más reciente.
- [x] Implementar lectura concurrente de stdout/stderr, timeout, cancelación, escalado de señales y recolección del proceso desde esta fase.
- [x] Configurar logs fuera de stdout; limitar y evitar registrar contenido sensible innecesario. Resolver la ruta de `.orch/orch.log` desde el cwd de arranque de orch, independientemente del cwd de cada sesión.

#### Validación y aceptación 1B

- [x] Fixtures cubren identificación de conversación, mensaje, fin, error y eventos desconocidos/líneas inválidas; no se confunde mensaje con fin de turno ni se duplica contenido.
- [x] Un proceso de prueba determinista permite comprobar stderr abundante, salida no cero, EOF incompleto, timeout y cancelación con un descendiente en el mismo grupo. Estas pruebas no dependen del modelo ni consumen llamadas.
- [x] El smoke test real conserva contexto entre dos turnos y usa el cwd solicitado en ambos lanzamientos.
- [x] Un ejecutable ausente, una autenticación inválida o un cwd inválido producen un error accionable; nunca un falso éxito.
- [x] Tras cancelar o vencer el timeout, el hijo directo queda recolectado y los descendientes controlados del grupo no siguen ejecutándose.
- [x] Pasan `cargo check` y `cargo test`. La prueba real con proveedor es explícita y separada de los tests offline.

**Entrega 1B:** binario headless Codex verificable, README y contrato sustentado en fixtures. No requiere MCP, persistencia, configuración global ni implementar todavía agy.

Resultado 1B (2026-11-26): proyecto Cargo edición 2024 y Rust mínimo verificado 1.100; toolchain instalado temporalmente en `/tmp/orch-rust`, sin modificar el shell. El smoke real del runner completó dos turnos, mantuvo el ID y recuperó el marcador; se comprobaron los cwd de ambos hijos mediante `/proc`. Las ocho pruebas offline cubren fixtures, errores, límites, concurrencia de pipes, reanudación, SIGINT/SIGTERM, timeout y limpieza de grupos. Las pruebas de señales de la CLI fallan en el entorno restringido de estas herramientas y pasan en el host: la suite completa se verifica allí, sin saltarlas. Pasan `cargo check`, `cargo test`, rustfmt y Clippy con warnings denegados. No se probaron ediciones ni políticas de herramientas reales de Codex; el parser inicial requiere un mensaje final y no normaliza todavía herramientas/deltas. Ver [README](README.md).

#### 1C. Agregar agy/Gemini como segundo runner

- [x] Después de validar 1B, implementar el parser agy sobre las fixtures 1A-agy y extraer el contrato mínimo común con Codex.
- [x] Agregar `--smoke-test agy --model <slug> --cwd <ruta>`; mantener `--smoke-test codex`. Fijar el modelo explícitamente en las pruebas de Gemini y repetirlo al reanudar.
- [x] Ejecutar un proceso por turno con `--print`, `--output-format stream-json` y `--conversation <id>` para continuar; usar el cwd del proceso, no `--project` como sustituto.
- [x] Mantener las opciones de sesión verificadas (`--mode plan --sandbox --settings '{"toolPermission":"strict"}'`) durante las pruebas iniciales; no activar auto/accept-edits ni bypass para evitar rechazos. Separar rechazo de permisos de fallos de protocolo.
- [x] Probar errores sin `init`/ID, `step_update` incremental, texto final sin duplicación, `denied_actions` y exit codes no exitosos. Verificar cwd/modelo/permisos declarados en `init`.
- [x] Aplicar al runner agy los controles de timeout, cancelación y recolección de procesos de 1B, considerando el servidor local que inicia el CLI. No dar por probada la limpieza por observar que salió el proceso principal.

**Aceptación 1C:** ambos smoke tests reales conservan conversación y cwd; agy usa el Gemini solicitado. Las pruebas offline distinguen éxito, error y permisos denegados sin duplicar respuestas. Pasan `cargo check` y `cargo test`. Las pruebas de ediciones se habilitan solo después de verificar una política específica para cada proveedor.

Resultado 1C (2026-11-27): ambos smoke tests reales completaron dos turnos, recuperaron el marcador y mantuvieron el ID. El cwd se comprobó mediante `/proc` en los cuatro lanzamientos, y agy confirmó `gemini-3.8-flash-low` y permisos `strict`. En el primer intento ambos turnos iniciales vencieron. agy informó `trajectory not found` y dejó un proceso en otro grupo fuera de la limpieza de orch. Las pruebas offline de señales verifican el hijo directo y el descendiente controlado de ambos runners. Ver [README](README.md).

### Fase 2 — Control de sesiones concurrentes

Objetivo: administrar dos sesiones independientes usando los runners validados.

- [x] Implementar sesión, identificadores internos y controlador por sesión con comandos `SendTurn`, `Cancel` y `Close`.
- [x] Validar alias únicos y cwd accesible al crear la sesión.
- [x] Mantener historial y estado en memoria.
- [x] Rechazar un segundo turno sobre una sesión ocupada; permitir que otra sesión avance en paralelo.
- [x] Correlacionar cada evento con sesión y turno. Cancelar una sesión no afecta a las demás.
- [x] Definir la recuperación tras cancelación/fallo: conservar el ID del proveedor si existe; no reintentar ni crear otra conversación silenciosamente si la reanudación falla.
- [x] Implementar apagado global con plazo acotado para todos los controladores.

**Aceptación:** pruebas offline con dos sesiones y procesos controlados verifican concurrencia, rechazo `busy`, asociación de eventos, cancelación selectiva y apagado. Una prueba real con una sesión Codex y otra agy/Gemini, de dos turnos cada una, verifica continuidad, selección de modelo y cwd en dos directorios distintos.

Resultado fase 2 (2026-11-27): el smoke test `--smoke-test concurrent` completó dos turnos por proveedor con Codex 0.172.0 y agy 1.5.17 / `gemini-3.8-flash-low`. Ambas sesiones conservaron su ID y recuperaron su marcador. Se comprobó con `/proc` que los dos proveedores coincidieron en ejecución y usaron el cwd correspondiente en los cuatro lanzamientos. El historial y las notificaciones se exponen en memoria para la TUI de fase 3.

### Fase 3 — TUI mínima para iterar la ergonomía

Objetivo: completar el flujo diario básico desde el teclado con Codex y agy/Gemini.

- [x] Agregar `ratatui` y `crossterm`; integrar teclado y eventos de sesiones sin bloquear el renderizado ni la entrada.
- [x] Layout inicial: lista de sesiones a la izquierda, conversación e input a la derecha, barra de estado con atajos y un indicador de respuesta activa. Mostrar alias, proveedor y cwd; ajustar el layout ante resize y terminales pequeñas.
- [x] Mantener el campo de mensaje listo para escribir y un modal de creación de sesión.
- [x] Conservar borrador y posición de scroll al alternar sesiones. Seguir la salida nueva solo si el usuario está al final del historial.
- [x] Diferenciar los mensajes por el fondo y mostrar errores y cancelaciones en la conversación; mantener accesible el input para recuperación.
- [x] Manejar raw mode y pantalla alternativa mediante una guarda de restauración, incluso ante inicialización parcial, errores y panic. Apagar procesos mediante la ruta común de cierre.

Atajos del MVP:

| Tecla | Acción |
| --- | --- |
| `Enter` | Enviar el mensaje. Si la sesión está ocupada, el borrador se conserva |
| `Shift+Enter` o `Ctrl+j` | Insertar un salto de línea |
| `Alt+↑` / `Alt+↓` | Cambiar de sesión y conservar el borrador y el scroll |
| `PgUp` / `PgDn` | Desplazar el historial |
| `Esc` | Cancelar el turno activo de esa sesión |
| `Ctrl+n` | Crear una sesión |
| `Alt+q` o `Ctrl+c` | Cerrar Orch y restaurar la terminal |

En el modal, `↑/↓` o `Tab` cambian de campo, `Enter` confirma y `Esc` cierra. Un alias vacío genera uno a partir del directorio y el proveedor, con un sufijo que incorpora el modelo solicitado. Un cwd inválido mantiene abierto el modal con el error y los valores ingresados.

**Aceptación:** crear dos sesiones con distintos cwd, enviar y reanudar turnos, alternar conservando borradores/scroll y cancelar una generación, todo sin mouse. La otra sesión sigue operativa. Verificar resize, salida de orch y fallo de inicialización parcial: no quedan procesos controlados ni modos de terminal activos. La TUI nunca imprime logs en pantalla.

El 27 de noviembre de 2026 una prueba real de la TUI creó por teclado dos sesiones con Codex 0.172.0 y agy 1.5.17 / `gemini-3.8-flash-low`. Los dos proveedores recuperaron su marcador en el segundo turno. Se verificaron los cwd y la recolección de los hijos directos mediante `/proc`. Las pruebas offline en pseudoterminal verifican navegación, borradores, scroll, cancelación selectiva, resize, salida por teclado y restauración de termios ante una inicialización parcial.

**Punto de revisión:** usar este flujo en repositorios reales y ajustar teclas, legibilidad y estados antes de sumar infraestructura. No es necesario completar todo el roadmap para empezar a usar orch.

Resultado de la revisión (2026-12-08, [PR #5](https://github.com/amengual-ln/orch/pull/5)): la TUI de agy muestra la respuesta incremental y la actividad de herramientas mediante ACP. Las solicitudes aparecen en un panel debajo del historial. `y` permite una vez, `n` deniega y `Esc` cancela el turno. `PgUp` y `PgDn` aparecen en el panel cuando hay más detalles de los que caben. Se probó manualmente con agy autenticado la lectura de `PLAN.md` desde el proyecto y se validó el panel actualizado. Las pruebas offline verifican aprobación, denegación, desplazamiento por una solicitud larga, cancelación, reanudación y bloqueo de una lectura por un enlace simbólico que sale del proyecto. La validación completa de lectura por proveedor sigue registrada como deuda de acceso a archivos.

## 4. Roadmap posterior

Las fases 1 a 3 están completas en `main`. La fase 4 está en curso. No crear sus módulos o dependencias por anticipado.

### Fase 4 — Persistencia, configuración y Claude

- [x] Guardar los metadatos y eventos normalizados de la TUI bajo `.orch/sessions/` en el cwd de arranque. Cada sesión tiene un journal JSONL con cabecera de versión 1. Al restaurar, Orch descarta una última línea sin salto de línea y conserva los registros completos.
- [x] Restaurar las sesiones y registrar como interrumpido cualquier turno que quedó abierto. Enviar un nuevo mensaje reanuda con el mismo ID del proveedor cuando se llegó a guardar. Los errores de reanudación quedan visibles.
- [x] Eliminar la sesión seleccionada con `Ctrl+d` y confirmación explícita. Se borran el journal y el perfil local de agy una vez terminado el turno. Una limpieza interrumpida se retoma al iniciar Orch.
- Se verificó la reanudación desde la TUI con Codex 0.177.4 y agy 1.5.29. Ambos recordaron su marcador después de reiniciar Orch. agy necesita su perfil privado por sesión para recuperar la conversación. Las autorizaciones de lectura se vuelven a pedir al reiniciar.
- [x] Mostrar la rama y un resumen del estado Git del cwd de la sesión seleccionada. La consulta usa la salida porcelain de `git status` en segundo plano y se cancela al cambiar de directorio o cerrar la TUI.
- [x] Documentar la compilación, la instalación desde el código fuente y el uso de un binario de GitHub Releases. [Guía de compilación e instalación](README.md#compilar-e-instalar)

#### Prioridad inmediata antes de 4A — Interacción en el chat

- [ ] Mover el indicador «Respondiendo» del encabezado al pie del chat, junto a la salida más reciente y encima del campo de escritura. Mantenerlo visible mientras el turno esté activo sin forzar el scroll si se está leyendo el historial.
- [ ] Destacar la respuesta final frente a los mensajes intermedios y las acciones del modelo. Probar negrita suave para la respuesta final o atenuar ligeramente los mensajes intermedios, cuidando el contraste y la legibilidad en temas claros y oscuros.
- [ ] Permitir que `Enter` durante un turno activo agregue el mensaje a una cola de la TUI por sesión. Mostrar cuántos mensajes quedan pendientes. Al liberarse esa sesión, enviar los mensajes en orden como un único lote en el siguiente turno. Mantener el control `busy` del controlador para impedir turnos simultáneos. Definir qué hacer con el lote ante cancelación, error o cierre.
#### 4A. Configuración global

- [ ] Leer `~/.config/orch/config.toml` para elegir proveedor y modelo predeterminados, rutas de ejecutables, timeout de inactividad y políticas de permisos verificadas.
- [ ] Definir y probar la precedencia entre opciones explícitas de la CLI, TOML y valores predeterminados. Conservar el comportamiento actual si falta el archivo e informar los errores de configuración.
- [ ] Verificar que los argumentos adicionales no puedan invalidar silenciosamente la política elegida. Documentar las opciones con un ejemplo.

#### 4B. Claude

- [ ] Verificar el protocolo real de inicio y reanudación con fixtures anonimizadas. Probar `--include-partial-messages` si se necesitan deltas.
- [ ] Integrar el runner en la TUI y normalizar sus eventos. Ampliar el contrato compartido solo cuando lo exijan diferencias verificadas.

#### 4C. Validación de los tres proveedores

- [ ] Probar continuidad tras reiniciar, cwd por sesión, errores, permisos denegados, cancelación y un único evento terminal por turno con Codex, agy y Claude.
- [ ] Ejecutar los checks offline y registrar por separado las versiones, resultados y limitaciones de los smoke tests reales.

### Fase 5 — Contexto entre sesiones y MCP

Primero incorporar `@alias`: autocompletado e inserción de una copia acotada del último resultado completado, con origen visible. Definir límite de tamaño y comportamiento si todavía no hay resultado. Luego habilitar acceso de agentes a otras sesiones por MCP.

- Elegir un SDK MCP mantenido y fijar una versión de protocolo compatible. Implementar inicialización, negociación de capacidades y ciclo de vida además de `tools/list` y `tools/call`.
- Usar Streamable HTTP en `127.0.0.1:0`, con validación de Origin y autenticación local. Asociar cada cliente a su sesión mediante credenciales emitidas por orch; no confiar en un identificador de origen declarado por el agente.
- Empezar con `list_sessions` y `get_session_context`, con límites de tamaño y alcance explícito entre proyectos.
- Agregar `ask_session(target, question)` sobre los controladores existentes. El servidor controla origen, cadena y profundidad; `hop_count` no es un parámetro confiable del modelo.
- Rechazar autoconsultas, destinos ocupados y ciclos; limitar inicialmente la cadena a dos saltos. Propagar su contexto desde orch a los turnos derivados.
- Aplicar timeout y cancelación a las consultas. Una consulta no mantiene locks mientras espera; solo cancela el turno destino que ella creó, nunca uno ajeno.
- Leer `~/.orch/shared/mcp.json` antes de cada lanzamiento/reanudación y fusionarlo con el servidor interno sin modificar el registro. Ausente equivale a vacío; JSON inválido o colisión con el nombre reservado `orch` impiden el lanzamiento con un error claro.
- Verificar la inyección MCP por proveedor, incluyendo reanudaciones. Cuando esta integración exista, los smoke tests también deben cubrirla.

**Aceptación a desarrollar:** A consulta a B sin intervención humana; se rechazan B ocupado, A→A y A→B→A; se cumple el límite de profundidad aunque el agente intente reiniciarlo. Timeout y cancelación liberan los turnos asociados. Probar autenticación, inicialización y configuración fusionada con registro ausente, inválido y colisiones.

Referencia de transporte y ciclo de vida: [especificación MCP](https://modelcontextprotocol.io/specification/2025-06-18/basic/transports).

### Fase 6 — Memoria y skills compartidas

Inicializar idempotentemente `~/.orch/shared/` con `mcp.json`, `memory/` y `skills/`, preservando datos existentes.

- Markdown como fuente de verdad para memoria; SQLite FTS5 como índice reconstruible. Serializar escrituras, reemplazar documentos de forma atómica y definir reparación tras fallo entre documento e índice, incluyendo acceso desde varias instancias de orch.
- Herramientas MCP `memory_search(query)` y `memory_write(topic, content)`, con resultados acotados, referencias y confinamiento de rutas que contemple symlinks.
- Herramientas `list_skills()` y `load_skill(name)` para archivos `SKILL.md`, con validación y confinamiento equivalentes.
- Documentar que la memoria es global entre proyectos y que las consultas pueden divulgar ese contenido a los proveedores utilizados.
- Sincronización opcional de symlinks según convenciones verificadas de cada proveedor: desactivada por defecto, sin sobrescribir archivos y con conflictos visibles. El acceso MCP funciona sin enlaces.

**Aceptación a desarrollar:** escritura desde un proyecto y búsqueda desde otro tras reiniciar; índice consistente o reparable ante concurrencia/fallo; lectura de skills por cada proveedor sin symlinks; enlaces opcionales preservan archivos existentes.

### Fase 7 — Mejoras de interacción y visuales

- `Ctrl+k`: command palette fuzzy para crear/cerrar sesiones, exportar Markdown y limpiar historial, con semántica explícita respecto de persistencia y conversación del proveedor.
- La fase 3 incorporó detección del protocolo de teclado Kitty para `Shift+Enter`, con `Ctrl+j` como alternativa. `Ctrl+Enter` queda reservado.
- Balancear `PushKeyboardEnhancementFlags`/`PopKeyboardEnhancementFlags` incluso ante errores y mantener el arranque operativo si la detección falla.
- Mejorar bloques de código y presentación según el uso real.
- Imágenes opcionales con `ratatui-image`: detectar gráficos Kitty por separado del protocolo de teclado, respetar scroll/layout y mostrar referencia textual cuando no haya soporte.

### Investigación pendiente — Ejecución remota y desatendida

**Objetivo.** Lanzar trabajo desde Orch, apagar la computadora local y recuperar el progreso y los resultados al volver, incluso cuando varios agentes colaboran en una tarea.

- [ ] Identificar qué interfaces públicas ofrecen Codex (incluida la referencia «dots», por confirmar) y los swarms de terceros. Compararlas con ejecutar Orch en un servidor propio. Distinguir el control remoto de un proceso local de la ejecución independiente del equipo de origen.
- [ ] Evaluar por alternativa cómo enviar el proyecto, aislar cambios entre agentes, seguir el progreso, cancelar, reconectar sin duplicar tareas y recuperar cambios, pruebas y artefactos. Registrar límites de concurrencia, costos, manejo de secretos y qué ocurre si se pide una aprobación sin nadie conectado.
- [ ] Diseñar una prueba con un repositorio descartable. Desconectar el equipo de origen, verificar que el trabajo avanza y recuperar el resultado desde otra sesión. Repetir con varios agentes y un fallo parcial. Documentar qué se pudo verificar, qué queda fuera de alcance y cuál sería la primera integración viable.

## 5. Reglas de ejecución y verificación

Las reglas permanentes y los comandos de calidad están en [AGENTS.md](AGENTS.md). El [check de CI](.github/workflows/ci.yml) exige 90% de cobertura de líneas de producción y pruebas de los flujos críticos. El 17 de diciembre de 2026 pasaron **41 pruebas offline** en Linux con **93,71% de cobertura** (3339 de 3563 líneas de producción, commit `726ffb5`).

- Completar y verificar cada fase inicial antes de avanzar; el roadmap posterior puede reordenarse según uso real. Actualizar este archivo con decisiones y resultados concretos.
- No usar `unwrap()` en producción. Errores del proveedor, eventos nuevos y stdout inválido no deben causar panic ni éxito silencioso.
- Nunca usar `println!`/`eprintln!` con la TUI activa; usar tracing en archivo. La CLI headless sí puede imprimir eventos normalizados.
- Dejar pruebas pequeñas y deterministas para parsing, transiciones y ciclo de vida de procesos. Usar mocks/procesos controlados donde permitan reproducir fallos; evitar suites que solo repitan la implementación.
- Ejecutar `cargo check` y `cargo test` en cada fase de código. Separar claramente tests offline de smoke tests reales, que requieren autenticación y pueden consumir cuota.
- Documentar qué se verificó realmente y qué quedó pendiente por entorno, versión o acceso al proveedor. Una fase no queda validada por compilar solamente.
