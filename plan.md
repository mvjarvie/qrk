# Qrk — plan pendiente

Orden propuesto: primero lo que se nota cada día, luego privacidad y por último lo grande.
Cada bloque se prueba en la app (CDP) antes de pasar al siguiente.

## Bloque 4 — Privacidad y energía (aplazado del plan anterior)

1. **Contenedores de pestañas**: cada contenedor (Personal, Trabajo, Compras…) con su propio perfil
   de WebView2 (cookies y sesiones separadas). Color en la pestaña y "Abrir en contenedor…" en el menú
   contextual. Regla opcional: un sitio siempre en su contenedor.
2. **Anti-fingerprinting** (interruptor en Privacidad): ruido leve en canvas/WebGL/audio, `navigator`
   uniforme (hardwareConcurrency, deviceMemory, plugins), lista de fuentes reducida. Excepción por sitio.
3. **Modo ahorro de batería**: se activa solo al desenchufar (o a mano). Hiberna antes las pestañas
   de fondo, limita animaciones/timers en segundo plano, vídeo máx. 720p, desactiva la translucidez.

## Bloque 5 — Favoritos y pestañas

4. ✅ **Gestor de favoritos** en Opciones: carpetas, renombrar, mover (arrastrar), borrar, buscar.
5. ✅ **Guardar en carpeta** al pulsar ★: mini-diálogo con nombre y carpeta.
6. **Carpetas también en la barra vertical** (plegables, como "Favoritos").
7. ✅ **Grupos de pestañas** con nombre y color, plegables; guardar un grupo como sesión.
8. ✅ **Pestañas verticales con árbol** (las abiertas desde otra quedan anidadas) — opcional.
9. ✅ **Vista previa al pasar el ratón** por una pestaña (miniatura + RAM que usa).

   - ✅ Extra: pestañas abiertas desde otra quedan anidadas en un cuadro (lateral: debajo e indentadas; superior: a la derecha).

## Bloque 5b — Distintivo de Qrk

25. ✅ **Buscar en todo lo visto**: la paleta ya busca en el texto de pestañas e historial indexado; ahora `?texto` muestra solo resultados de contenido (hasta 20, con fragmento).
26. ✅ **Espacios de trabajo**: puntos de color integrados en la fila de "Pestañas" (lateral) o junto a las pestañas (superior); el activo muestra su nombre. + crea, doble clic renombra, clic derecho: color, renombrar y eliminar; "Mover a espacio" en el menú de pestaña. Cada espacio tiene sus pestañas, grupos y color. Cada espacio tiene su propio perfil WebView2 (cookies y sesiones separadas; el espacio 1 conserva el perfil original). Pendiente: las extensiones solo se cargan en el perfil del espacio 1.
27. ✅ **Sesión completa al reiniciar**: se guardan el anidado, los grupos (nombre/color/plegado), los espacios, las fijadas, los títulos y la pestaña activa.
28. ✅ **Traducción de páginas** (ítem 20): interruptor + idioma en Opciones › General, comando "Traducir página / ver original" y entrada en el menú de pestaña. Usa Google Translate (no oficial); traduce primero lo visible y se puede revertir.
29. **Modo split útil** (por diseñar): ver propuesta en la conversación.

## Bloque 6 — Importación y sincronía

10. Importar también: **historial completo**, **motor de búsqueda y página de inicio**, **zoom/permisos por sitio**.
11. **Contraseñas de Firefox/Zen** (descifrado NSS de key4.db).
12. **Exportar/importar copia de seguridad** de Qrk (ajustes, favoritos, contraseñas cifradas con clave propia).

## Bloque 7 — Contraseñas

13. **Detector de contraseñas repetidas/débiles** en el gestor.
14. **Comprobación de filtraciones** (Have I Been Pwned por k-anonimato, solo con permiso).
15. **Códigos 2FA (TOTP)** guardados junto a la credencial y autocompletados.

## Bloque 8 — Comodidad

16. **Comandos rápidos en la paleta** (">" ajustes, "@" pestañas abiertas, "#" historial).
17. **Atajos configurables** en Opciones.
18. **Captura de pantalla** de la página (visible o completa) a portapapeles/archivo.
19. **Notas rápidas por sitio** (panel lateral).
20. ✅ **Traducción de página** (ver 28; falta poder elegir otro servicio).

## Bloque 9 — Calidad

21. Tema oscuro: revisar el desplegable de favoritos y todos los paneles.
22. Arranque más rápido: crear la ventana del menú y webviews secundarios en segundo plano.
23. Tests: CDP automatizado para barra, favoritos, contraseñas e iconos.
24. Release: icono, instalador y auto-actualización.

## Comandos de seguridad (Claude Code)

Plugin oficial **Claude Security** (varios agentes; cada hallazgo se verifica). Pide confirmar tiempo y consumo antes de empezar.

- Todo el repo, ligero (un solo investigador): `/claude-security scan the whole repository at low effort`
- Solo una parte: `/claude-security scan src/adblock.rs and src/youtube_lite.rs at low effort`
- Solo los cambios sin commit: `/claude-security scan my changes`
- Más a fondo: cambiar `low` por `medium` o `high` (gasta mucho más).

`/security-review` es otro comando, el básico: solo revisa los cambios respecto a GitHub. En este repo necesita antes `git remote set-head origin -a`.
