# Entrega, instalacion y operacion

## 1. Cortes independientes

| Corte | Contenido | No requiere |
|---|---|---|
| A: entender y consultar | E00-E04, mapa y paleta nativa readonly | LLM, archivos/pantalla, grants de actuacion nuevos |
| B: actuar y aprender | E05-E10, metas, expansion, receipts y auditoria | Codigo nativo evolutivo o transferencia general |
| C: integrar contexto | E11/E12 aprobados, Spotlight/Atajos y conectores elegidos | Activar todas las fuentes ni sincronizar contenido |
| C1: aprender de la persona | E12 + E16 P0/P1 opt-in; preferencias/correcciones y patrones con origen | Autoobservacion global ni ejecucion por repeticion |
| C2: ensayar imitacion | E17 P2, sugerencias y ensayo Shadow sin efectos | Grants ExecuteRoutine ni comparacion causal |
| C3: ejecutar y evaluar | E18 P3/P4, solo acciones aprobadas, receipts/undo y estudio de tarea | Que P4 este aprobado solo porque P3 ejecute |
| D: investigar evolucion | E13/E14 y E15 experimental | Afirmar consciencia/AGI/etapa VI conseguida |

No esperar al ultimo corte para entregar una app util. Cada corte tiene un gate integrado; no un release build por cada pequeno cambio.

C1/C2/C3 son subcortes incrementales posteriores al fundamento C (E11/E12), y su numeracion E16-E18 permite continuar E13-E15 en paralelo si existe equipo independiente de escritura. **Estado 2026-11-09:** A/B/C/D y C1/C2/C3 son paquetes de entrega **propuestos**; esta carpeta no aporta prueba de implementacion/despliegue ni consentimiento para fuentes personales.

## 2. Packaging

Mantener binarios y scripts oficiales Rust. Anadir bundle `Apollo.app` de usuario con identificador propuesto `com.eduardocortez.apollo.companion`, firma y version propias ligadas al mismo release manifest.

Inicialmente el daemon conserva su instalacion root actual y el Context Agent su LaunchAgent existente. La app se conecta, no instala otro root helper. No duplicar el agente ni el icono/menu si el usuario cambia al cliente nuevo.

Arranque de la app: item de inicio opt-in; evaluar `SMAppService` para el bundle apropiado. No usar esa migracion para reescribir simultaneamente todo el instalador root. Mostrar estado deshabilitado por macOS y dejar que el usuario lo habilite; no insistir silenciosamente.

Firmar nested code antes del bundle, verificar integridad y, para distribucion Developer ID, notarizacion/stapling segun el canal. Desarrollo local ad-hoc queda marcado y no se trata como identidad de produccion por bundle ID solamente.

## 3. Manifest del release

Ampliar manifest existente con app hash/version, protocolo de sesion, schemas, build capabilities y SDK/deployment target. Conservar compatibilidad del daemon/CLI y declarar minimo cliente/servidor para nuevas facultades.

Publicar que esta compilado y que esta efectivo: app nativa, gateway, App Intents, Core Spotlight, lenguaje local y conectores. No inferir instalacion correcta porque un `.app` exista en disco.

Un artefacto no puede mezclar bins anteriores y una app nueva sin compatibilidad declarada. El hash identifica bytes, no prueba correccion ni consentimiento.

## 4. Integracion antes del build

Un propietario integra APIs compartidas; agentes revisores solo lectura y sin Cargo. Congelar contratos/escenarios de la entrega, una revision adversarial conjunta y una pasada de correccion mecanica.

Secuencia de verificacion:

1. Tests Rust enfocados y afectados por tareas pendientes, con perfil/lock oficial.
2. Swift unit/UI tests contra servidor fixture y contratos cross-language.
3. Tests Node/Python afectados, workspace completo y E2E seriales del daemon segun herramientas actuales.
4. fmt, Clippy y `git diff --check`; deuda preexistente separada de regresiones.
5. Un build release Rust oficial y un build de app con toolchain seleccionado; no ejecutarlos en paralelo bajo carga de memoria.
6. Manifest/hashes/firma y disponibilidad de todos los componentes.

No repetir comandos amplios sin cambios que puedan afectar el resultado. Si el gate oficial ya construye el release, reutilizar esa construccion, no hacer otra independiente para tranquilizarse.

Comandos de referencia, a reconfirmar en el CURRENT tree antes de ejecutarlos:

```bash
cd /Users/edcrtz/Documents/Codex/2026-07-04/in/work/apollo-silicon-reactor
./scripts/apollo-deploy-gate.sh --help

# Durante E04 y posteriores, cuando exista el proyecto:
xcodebuild test \
  -project apps/apollo-companion/ApolloCompanion.xcodeproj \
  -scheme ApolloCompanion \
  -destination 'platform=macOS'
```

Este documento no es una orden de desplegar ahora. Flags, identities de firma y servicios se validan al preparar el corte; no inventar opciones de skip o contrasenas persistentes.

## 5. Instalacion guardada

Antes: leer estado vivo autorizado, fijar baseline comparable y backup de binarios/config/manifest. Mostrar comando y pedir aprobacion para efectos compartidos; compilar como usuario, nunca con sudo.

Instalar por el deployer oficial y empaquetador de app aprobado. No tocar learned state para mejorar scores. Verificar launchd, binario activo/hash, socket, epoch, timestamp de metricas y autenticacion de broker/app. El daemon funcionando no prueba que el Context Agent o la app esten conectados.

Nuevas facultades comienzan readonly/Shadow. Grados de autonomia, indexacion, generacion, conectores y experimentos se activan separadamente. La confirmacion del instalador no concede observacion de pantalla o todos los archivos.

Los permisos CollectBehavior, LearnBehavior, RecommendRoutine, SimulateRoutine y ExecuteRoutine aparecen Off por defecto, con selector de fuente/workflow/UID/finalidad y expiracion. C1 no habilita C2/C3 y C2 no habilita C3. Preview de una version puede autorizar solo sus pasos y duracion; exportacion y efectos externos no compensables tienen confirmacion propia. El dashboard refleja por separado permitido, ensayado, ejecutado, observado y mejorado.

## 6. Observacion posterior

>=1,000 ciclos despues de warmup y soak >=24 h para caminos residentes. Comparar ventanas de carga equivalente y registrar p50/p95/p99, CPU/footprint por proceso, energia disponible, errores, colas, refaults y medios.

Probar abrir/cerrar la app, desconectar broker, bloquear pantalla, cambiar usuario/sesion y reiniciar. Ningun caso puede dejar acciones no restaurables ocultas o deshabilitar la optimizacion actual.

Para C1-C3 ejecutar X45-X58 antes del gate: correccion/forget durante trabajos pendientes, action replay/nonce, usuario cambiado, kill/restart en paso parcialmente ejecutado, captura/indice tardio y compensacion fallida. Un simulador no se usa para verificar efectos reales; para P4 se requiere trabajo prospectivo con consentimiento y baseline manual.

Estado del release: codigo verificado, instalado, observado, beneficio pendiente/medido y capacidades experimentales separadas. No llamar completo al To-Be porque se instalo Corte A.

Para la extension personal, registrar exactamente cinco etapas: **P0 Pending, P1 Pending, P2 Pending, P3 Pending, P4 Pending** al publicar este plan. Futuros reportes incluyen evidencia de `code-tested / installed / consent-enabled / field-observed / benefit-verified`, la identidad del build y los contextos cubiertos; una prueba sintética de P2 nunca justifica mostrar P3 disponible.

## 7. Rollback y degradacion

- UI con regresion: cerrar/deshabilitar cliente nuevo, conservar CLI/menubar anterior.
- Broker/canal nuevo con problema: deshabilitar facultades de sesion y mantener control root actual.
- Representacion/candidato con deriva: volver a generacion compatible o retirar consejo; no revertir todo el daemon automaticamente.
- Fuga de privacidad, corrupcion, crash o actuacion insegura: detener componente afectado, preservar evidencia acotada y aplicar recuperacion segura.
- Presion/termica: cancelar opcional, no purgar para hacer sitio a la UI/LLM.
- AIS bajo/fresco: diagnosticar, nunca rollback aislado por score.
- Preferencia corregida o fuente olvidada: invalidar sugerencias derivadas, retirar modelo incompatible y detener futuros pasos de esa rutina.
- Rutina detenida/compensacion fallida: bloquear siguientes pasos, guardar receipts por paso y mostrar lo que quedo irreversible/partial. Nunca declarar restauracion exitosa si una accion externa persiste.

Desinstalacion elimina servicios/bundle elegidos y tokens/grants propios; ofrece politica explicita para datos locales e items indexados. No borrar archivos fuente del usuario ni modificar su Spotlight global.

## 8. Mantenimiento

Inventario de schemas/consumidores, pruebas de compatibilidad y ablation periodica bajo demanda. Cada conector/modelo tiene propietario, costo, ultimo uso y motivo de retencion. Retirar lo que ya no aporta antes de agregar otra capa.

Nuevas APIs/SDK del SO se prueban como otra capacidad, sin cambiar el baseline portable del cerebro. Transferencia y autoedicion permanecen experimentales hasta su aceptacion independiente.

El programa de comportamiento permanece local por UID, con evaluacion de utilidad a plazo y retirada de rutinas que no aportan o generan perjuicios. Antes de afirmar beneficio personal, publicar comparacion manual/consejo/ejecucion y costo neto, incluyendo resultados negativos, sin inflar AIS/Gold. Cada grant se administra y revoca independientemente del release de los binarios.
