<div align="center">

<img src="assets/logo.png" width="120" alt="Qrk">

# Qrk

**Un navegador rápido, privado y hecho a tu manera.**
Espacios, pestañas verticales, paleta de comandos, torrents y contraseñas en un solo lugar. Sin cuentas ni telemetría.

[![Última versión](https://img.shields.io/github/v/release/mvjarvie/qrk?style=for-the-badge&color=5b3df5&label=descargar)](../../releases/latest)
![Plataforma](https://img.shields.io/badge/Windows-10%20%7C%2011-5b3df5?style=for-the-badge&logo=windows11&logoColor=white)
![Hecho con Rust](https://img.shields.io/badge/Rust-%23000000.svg?style=for-the-badge&logo=rust&logoColor=white)

</div>

---

## ✨ Por qué Qrk

| | |
|---|---|
| 🗂️ **Espacios de trabajo** | Trabajo, ocio, compras… cada espacio con sus pestañas, grupos y sesiones separadas. |
| 📑 **Pestañas verticales con árbol** | Las pestañas abiertas desde otra quedan anidadas. Grupos con nombre y color, y vista previa al pasar el ratón. |
| ⌨️ **Paleta de comandos** | Busca pestañas, historial y *el texto* de lo que ya viste. Todo desde el teclado. |
| 🧲 **Torrents y descargas aceleradas** | Descargas con varias conexiones y cliente de torrents integrado. Sin programas extra. |
| 🔑 **Gestor de contraseñas** | Cifrado con Windows (DPAPI) y confirmación con **Windows Hello** antes de ver nada. Importa desde Chrome, Edge y otros Chromium. |
| 🛡️ **Privacidad por defecto** | Bloqueo de anuncios y rastreadores, HTTPS siempre que se puede, limpieza de parámetros de seguimiento y aviso de phishing **local**. |
| 🌍 **Traductor y modo lectura** | Traduce la página y vuelve al original en un clic. |
| 🧩 **Extensiones** | Instala extensiones de la tienda de Chrome. |
| 🪟 **Diseño** | Modo compacto, pantalla dividida, tema claro y oscuro, material translúcido. |

## 🔒 Privacidad

- **Sin cuenta, sin telemetría.** Qrk no envía lo que visitas a ningún servidor.
- **Avisos de phishing y malware sin filtrar tu historial:** las listas se descargan y se comprueban en tu equipo. Ninguna URL que visitas sale de él.
- **Contraseñas cifradas** con la protección de tu usuario de Windows y desbloqueo con Windows Hello.
- **DNS seguro (DoH)** opcional.

## 📥 Instalar

1. Ve a **[Releases](../../releases/latest)** y descarga `Qrk-Setup.exe`.
2. Ejecútalo. Windows puede mostrar *"Windows protegió tu PC"* porque el instalador aún no está firmado: pulsa **Más información → Ejecutar de todas formas**.
3. Abre Qrk. Puedes ponerlo como navegador predeterminado desde sus ajustes.

> Requiere Windows 10 u 11 con WebView2 (ya incluido en Windows 11 y en la mayoría de equipos con Windows 10).

## 🛠️ Compilar desde el código

Necesitas [Rust](https://rustup.rs) y, para el instalador, [Inno Setup 6](https://jrsoftware.org/isinfo.php).

```bash
cargo run --release          # ejecutar
cargo test                   # pruebas
cargo build --release        # compilar target/release/qrk.exe
iscc installer.iss           # crear dist/Qrk-Setup.exe
```

Para compartir un binario sin rutas de tu equipo, compila con
`RUSTFLAGS="--remap-path-prefix=C:\Users\TU_USUARIO=C:\u"`.

## 🗺️ Hacia dónde va

Contenedores de pestañas con perfiles separados, anti-huella digital, ahorro de batería, 2FA integrado, copias de seguridad y autoactualización. Consulta [`plan.md`](plan.md) e [`IDEAS.md`](IDEAS.md).

---

<div align="center">
<sub>Hecho con 💜 y Rust · <a href="../../issues">¿Un fallo o una idea?</a></sub>
</div>
