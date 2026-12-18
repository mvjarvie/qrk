# Qrk: ideas para un navegador único

Qrk ya tiene: espacios, pestañas ancladas como tarjetas, modo compacto, pantalla dividida, paleta de comandos, torrents y descargas aceleradas, traductor, modo lectura, vigilar páginas, reglas por sitio y gestor de contraseñas. Estas ideas parten de ahí.

Leyenda de esfuerzo: 🟢 pequeño · 🟡 medio · 🔴 grande.

## 1. Página de inicio / barra de inicio

- 🟢 **Inicio como panel vivo.** Widgets en `qrk://inicio`: reloj, tiempo, últimas descargas, pestañas dormidas, favoritos del espacio activo. Cada espacio con su propio inicio.
- 🟢 **Barra de inicio como lanzador.** El cuadro de búsqueda acepta comandos: `> tema oscuro`, `= 3*45` (calculadora), `tr: hola` (traducir), `col: #ff8800` (muestra el color), `tz: tokio` (hora en otra ciudad).
- 🟡 **Inicio por contexto.** Por la mañana muestra tu rutina, por la noche tu ocio. Se decide por hora o por espacio.
- 🟡 **Resumen de «lo que dejaste a medias».** Vídeos con minuto guardado, artículos leídos al 60 %, descargas pausadas.

## 2. Barra lateral como centro de control

- 🟡 **Pestañas como árbol y por «proyecto».** Agrupar por tarea, no por sitio. Cerrar un proyecto guarda todas sus 
- 🟡 **Panel lateral web.** Una web fija (WhatsApp, chat de IA, música) en un lado, sin ocupar pestaña.

## 3. Plugins y extensiones propias de Qrk

- 🟡 **Mini-plugins en JS con permisos claros.** Un archivo `.js` + un `manifest.json` de 5 líneas. Qrk muestra qué permisos pide (leer página, descargas, portapapeles). Más simple que una extensión de Chrome.
- 🟡 **Reglas «si pasa X, haz Y».** Por ejemplo: «si abro un enlace de youtube.com en el espacio Trabajo, ábrelo en Ocio». Sin programar, con una lista de reglas.
- 🟡 **Scripts de usuario (estilo Greasemonkey) integrados.** Sin instalar nada: lista de scripts por sitio en Opciones.
- 🟢 **CSS por sitio.** Un campo para pegar CSS que se aplica solo a ese dominio (modo oscuro propio, ocultar cabeceras).
- 🔴 **Tienda de plugins de Qrk.** Solo cuando haya comunidad. Antes basta una carpeta de plugins.

## 4. Cosas que otros navegadores no hacen bien

- 🟡 **Descargas inteligentes.** Clasificar por tipo en subcarpetas, descomprimir al terminar, detectar duplicados, y dejar el torrent sembrando en segundo plano con límite de ancho de banda.
- 🟡 **Reproductor de torrents en streaming.** Ver un archivo mientras se descarga, sin esperar a que termine.
- 🟡 **Capturas con anotaciones.** Captura de la pestaña o de una zona, con flechas y texto, y copia al portapapeles.
- 🔴 **Sincronización entre equipos** (favoritos, espacios, ajustes) con cifrado extremo a extremo y sin servidor propio: carpeta de OneDrive/Dropbox.

## 5. Mezclas con otras herramientas

- 🟡 **IA local en la barra.** Resumir la página, explicar un párrafo, traducir en el sitio, usando un modelo local (Ollama/llama.cpp) para que nada salga del equipo. Ya tienes un servidor local en este PC.
- 🟡 **Búsqueda en tu historial por significado**, no solo por palabras («aquel artículo sobre baterías de sodio»). Con índice local.
- 🟢 **Atajos para tu stack.** Botón «abrir en el editor», «copiar como Markdown», «enviar a Obsidian/Notion» desde la paleta.
- 🟡 **Terminal o gestor de archivos como pestaña.** Pestañas que no son webs: un visor de carpetas, un visor de PDF propio, un bloc de notas.
- 🟡 **Apartado «Chats».** Cargar WhatsApp Web, Telegram Web, etc. como webs oficiales con nuestro diseño encima (CSS/JS inyectado, como los ajustes de YouTube), con una barra de servicios y avisos/no leídos unificados. Un cliente propio en Rust no: WhatsApp no tiene API oficial para cuentas personales (riesgo de suspensión). Telegram (TDLib) y Matrix sí permitirían cliente nativo. Extra posible: transcripción local de audios.
- 🟡 **Modo escritorio remoto ligero.** Ver y controlar otro equipo de tu red en una pestaña.

## 6. Privacidad y control (diferenciador fuerte)

- 🟢 **Panel «quién me sigue» por sitio**, con un número visible en la barra. Ya tienes el contador de bloqueos; falta el detalle.
- 🟡 **Contenedores por espacio.** Cada espacio con cookies separadas: dos cuentas de Google a la vez sin mezclarse.
- 🟡 **Pestañas autodestructivas.** Se borran solas (con sus cookies) tras X minutos o al cerrarlas.
- 🟡 **Huella digital aleatoria por sesión** (resolución, zona horaria, fuentes).

## 7. Detalles de interfaz que enamoranghjjghj
- 🟢 **Gestos de ratón** para atrás, cerrar y reabrir pestaña.
- 🟡 **Vista general de pestañas** con miniaturas (ya capturas `thumb`) y buscador.
- 🟡 **Animaciones al cambiar de espacio** y sonidos opcionales muy discretos.
- 🟡 **Modo cine:** oculta barra y bordes, atenúa el resto de la pantalla.