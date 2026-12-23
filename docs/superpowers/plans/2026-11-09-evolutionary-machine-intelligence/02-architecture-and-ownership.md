# Arquitectura y propiedad

## 1. Componentes del destino

```text
Persona / Spotlight / Atajos
          |
Apollo.app: paleta nativa + evidencia + permisos
          |
Broker de sesion del Context Agent (usuario, sin root)
  | contexto personal, conectores, metas y dialogo
  | PersonalBehaviorModel: patrones, preferencias, correcciones
  | RoutineLibrary: borradores, ensayos y feedback por UID
  | proyeccion tecnica tipada, nunca contenido libre
          |
Canal autenticado de sesion -> Gateway minimo del daemon
          |
WorldState + MachineUnderstanding + SelfModel
          |
Unified Cognitive Core
  | World Model / JEPA / NARS / Markov / MPC / causal
  | objetivos tipados + snapshots + consejos con procedencia
          |
Arbitraje sistemico unico + Continuity + Safety + consentimiento
          |
Actuadores existentes -> receipts -> outcomes -> Ledger
          |                                  |
          +---------- aprendizaje -----------+

Carencias -> agenda de investigacion -> ValueScheduler
 -> candidato -> replay/holdout/shadow/canary -> RSI
 -> generacion activa o rechazo/retirada

Codigo nuevo -> propuesta en laboratorio aislado
 -> revision -> build oficial -> deploy autorizado
```

El broker de sesion puede ejecutar solo acciones de usuario de su catalogo tras admision/consentimiento. No controla procesos root ni puede cambiar gates. Que existan ejecutores en dos fronteras no significa dos politicas sistemicas: cada paso del plan declara su propietario y autoridad antes de ejecutar.

Un demostrador o predictor de rutinas es exclusivamente **productor de propuestas**. El broker conserva la memoria personal y el historial de correcciones; el Core conserva exclusivamente decision sistemica. La simulacion utiliza un adaptador sin efectos y emite resultados sinteticos, nunca receipts de acciones reales ni autoridad de promocion. El ejecutor real de usuario consume solo planes tipados admitidos y revalidados paso a paso.

## 2. Propietarios unicos

| Estado/capacidad | Propietario | Consumidores |
|---|---|---|
| Capacidades y estado sistemico | Daemon / adaptadores existentes | Core, gateway y vistas publicables |
| Grafo tecnico y proyeccion de comprension | `MachineUnderstandingRuntime` propuesto | UnifiedState y consultas acotadas |
| Decision sistemica | `CognitiveRuntime` actual | Puentes de materializacion y actuadores existentes |
| Costo/ejecucion/outcomes reales | Telemetria y Ledger actuales | Automodelo, auditoria y aprendizaje |
| Metas humanas y contenido personal | Broker de sesion, por UID | Contexto/planes de usuario y proyecciones autorizadas |
| Patrones/preferencias, rutinas demostradas y feedback personal | `PersonalBehaviorModel` y `RoutineLibrary` propuestos dentro del broker del UID | Consultas personales, consejos y planes en estado Draft/Shadow |
| Ejecucion de pasos de usuario autorizados | Ejecutor catalogado del broker de sesion | Receipts y resultados observables por paso, sin prerrogativas root |
| Catalogo de permisos de sesion | Consent Broker ampliado | Gateway y ejecutor de usuario |
| Representaciones, candidatos y generaciones | RSI/GenerationStore existentes | Core y runtime de comprension |
| UI | `Apollo.app` nueva | No mantiene verdad tecnica ni autoridad propia |

El `CognitiveCore` del Assistant se convierte progresivamente en facade/consulta del propietario sistemico. Si conserva memoria conversacional o un modelo de lenguaje, vive en el plano de usuario; no replica el modelo de decision. Hacer la transicion con fixtures y migracion, no borrar checkpoints porque resultan incomodos.

**CURRENT / To-Be:** `companion_plane.rs` y `assistant_api.rs` ya contienen piezas de preferencias/metas, pero su existencia no prueba aprendizaje de habitos autorizado ni rutinas ejecutables. `PersonalBehaviorModel`, `RoutineLibrary`, sus APIs y su cableado son propuestas E16-E18; no se anuncian presentes en el daemon ni en la app instalada.

## 3. Plano de producto y plano de control

La interfaz puede cerrarse, actualizarse o fallar sin detener el daemon. El broker de sesion conserva sus tareas autorizadas sin una ventana abierta; no mantiene pesos generativos cargados para sostener un icono de menu.

Si no hay daemon, la paleta sigue mostrando acceso a configuracion, permisos, archivos autorizados y diagnostico de conexion. No publica estado cacheado como si fuera vivo ni promete optimizacion.

Si no hay broker, el daemon conserva sus fuentes sistemicas y vuelve al estado de contexto desconocido. No interpreta desconexion como usuario ausente o sin audio.

## 4. Flujo de consulta

1. UI crea `CommandEnvelope` con RequestId y consulta/cancelacion tipada.
2. Broker autentica al cliente, aplica alcance y resuelve contexto personal local.
3. Si necesita estado tecnico, pide una vista permitida al gateway del daemon.
4. Una consulta costosa usa snapshot inmutable y worker acotado; nunca retiene el lock del loop durante generacion o recorrido profundo.
5. Devuelve `AnswerBundle` con claims/evidencia/ausencias y watermark.
6. UI presenta resumen y permite profundizar en fuente, horario, confianza y limite.

No crear otro `CognitiveCore` por cada consulta ni enviar el prompt libre al daemon.

## 5. Flujo de meta y actuacion

Persona expresa meta -> broker interpreta `GoalContract` -> preview y limites -> consentimiento -> proyeccion `SystemGoal` tipada -> Core compara candidatos actuales con no actuar -> arbitraje/gates -> ejecucion -> receipt -> medicion -> actualizacion -> explicacion.

Los pasos de UI/documentos se resuelven en el usuario. Los pasos sistemicos van al propietario root existente. Todo tiene identidad, plazo, limite y estado terminal. Una frase como hazlo todo no equivale a conceder nuevos privilegios o acceso a todos los archivos.

### Flujo de demostracion, imitacion y mejora personal

```text
Fuente/workflow elegido + grants separados por finalidad (Off por defecto)
 -> episodio local autenticado + procedencia + exclusiones de privacidad
 -> hipotesis de patron/preferencia (corregible, nunca instruccion)
 -> borrador declarativo de rutina con <=8 pasos de catalogo
 -> replay/ensayo Shadow con adaptador sin efectos reales
 -> propuesta explicable + preview/digest/TTL y pasos compensables
 -> nuevo consentimiento de ejecucion o grant ExecuteRoutine vigente
 -> broker usuario / Core sistemico segun propietario del paso
 -> receipt exacto por paso + resultado observado + feedback explicito
 -> comparar con baseline de tarea -> mantener, degradar o retirar
```

El ensayo, la demostracion y la ejecucion tienen identidades, revisiones y terminales diferentes. La frecuencia de una secuencia o el texto recuperado de una fuente no crean `GoalContract`, permisos o instrucciones. Correccion, cierre de sesion, revocacion, cambio de contexto o deriva invalidan propuestas incompatibles antes de que se actue.

## 6. Flujo de evolucion

El Core detecta una carencia o recibe una pregunta sin soporte. La agenda prioriza investigacion por valor y presupuesto. Los expertos aconsejan, el scheduler concede trabajo y RSI administra candidatos/generaciones. La evidencia de validacion viaja separada de la propuesta.

Los candidatos no pueden llamar al promoter ni editar su evaluador. La evolucion de un metodo no modifica la definicion de exito a mitad del ensayo. El modelo activo y el validador se versionan y registran por separado.

## 7. Fuentes y actuadores

Usar `PlatformAdapter`, `CapabilityGraph`, Event Mesh, colectores y Fabric existentes. Nueva fuente requiere manifest, productor, frescura, limites y pruebas del consumidor. No anadir scans paralelos de procesos o IOKit desde cada modelo.

Las acciones disponibles no se reducen a boosts: QoS/I/O, preparacion, red y actuaciones sistemicas existentes conservan su autoridad. El To-Be no introduce escrituras privadas de kernel ni cambia la lista de procesos protegidos.

## 8. Limites que siempre quedan fuera de evolucion

Safety, Continuity, thermal limits, consentimiento, autenticacion, aislamiento, validacion de evidencia, receipts, rollback y autoridad de mutacion no son superficies que un candidato pueda relajar. Una mejora de estas piezas es un cambio de ingenieria revisado por el canal normal, no una autopromocion.
