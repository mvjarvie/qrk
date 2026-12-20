<p align="center"><img src="assets/logo.png?v=0.2.5" width="96" alt="Qrk"></p>

# Qrk

Un navegador para Windows hecho con Rust y WebView2. Lo empecé porque quería pestañas verticales, espacios separados y un gestor de contraseñas sin depender de ninguna cuenta.

Está en desarrollo: funciona y lo uso a diario, pero hay cosas a medias.

## Poca memoria

Los navegadores basados en Chromium suelen gastar mucha RAM, y Qrk intenta no hacerlo:

- Con un perfil vacío y una página abierta, Qrk usa unos **280 MB en total**, sumando todos sus procesos (el propio Qrk y los de WebView2). Es memoria privada medida con el Administrador de tareas de Windows, en una sola prueba, así que tómala como una referencia.
- **Las pestañas que no usas se duermen** a los 15 minutos (se puede cambiar) y se liberan hasta que vuelves a ellas.
- **Al cambiar de espacio**, las páginas del anterior se cierran al minuto (configurable).
- La vista previa de cada pestaña muestra cuánta memoria usa.

## Qué tiene

- **Espacios de trabajo.** Cada espacio tiene sus propias pestañas, grupos y cookies.
- **Pestañas verticales** con árbol: las que abres desde otra quedan debajo de ella. También hay grupos con nombre y color, y modo compacto.
- **Paleta de comandos.** Busca pestañas, historial y el texto de las páginas que ya viste.
- **Pantalla dividida**, modo lectura y traducción de páginas.
- **Descargas con varias conexiones** y cliente de torrents integrado.
- **Contraseñas.** Se guardan cifradas con DPAPI de Windows y piden Windows Hello para verlas. Se pueden importar desde Chrome, Edge y otros navegadores Chromium. Los de Chrome con cifrado "app-bound" no se pueden importar.
- **Bloqueo de anuncios y rastreadores**, HTTPS por defecto, limpieza de parámetros de seguimiento (`utm_*`, `fbclid`…) y DNS cifrado opcional.
- **Aviso de phishing y malware.** Descarga listas de dominios cada hora y las comprueba en local, así que las URLs que visitas no salen del equipo.
- **Extensiones de la tienda de Chrome.**

No hay cuenta, sincronización ni telemetría.

## Instalar

Descarga `Qrk-Setup.exe` desde [Releases](../../releases/latest) y ejecútalo.

El instalador no está firmado, así que Windows mostrará "Windows protegió tu PC". Pulsa *Más información* y luego *Ejecutar de todas formas*.

Necesita WebView2, que ya viene con Windows 11 y con casi todos los Windows 10 actualizados.

## Compilar

Hace falta [Rust](https://rustup.rs). Para el instalador, [Inno Setup 6](https://jrsoftware.org/isinfo.php).

```
cargo run --release     # ejecutar
cargo test              # tests
iscc installer.iss      # crea dist/Qrk-Setup.exe
```

Si vas a repartir el binario, compila con `RUSTFLAGS="--remap-path-prefix=C:\Users\TU_USUARIO=C:\u"` para que no lleve tu nombre de usuario en las rutas.

## Pendiente

Contenedores con perfiles separados, anti-huella digital, ahorro de batería, 2FA, copias de seguridad y autoactualización.
