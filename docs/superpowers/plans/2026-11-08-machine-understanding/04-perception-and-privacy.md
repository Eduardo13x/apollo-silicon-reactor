# Percepcion integral y privacidad

## 1. Cobertura, no omnisciencia

Comprender la maquina exige un mapa de dominios observados y no observados. El inventario incluye funcionamiento normal, cambios, dependencias y restricciones; no solo condiciones de stutter o presion. Cada fuente tiene productor identificado, permisos, frescura, unidades, costo y consumidor.

| Dominio | Hechos buscados | Fuentes candidatas y limite |
|---|---|---|
| Hardware/topologia | CPU, memoria, dispositivos, pantallas y capacidades | Adaptadores de `CapabilityGraph`, IOKit y APIs documentadas; no asumir por nombre M1/M4 |
| Procesos/servicios | Instancias, nacimiento/salida, parentesco, coaliciones observables, trabajo | Colector existente y eventos disponibles; task port restringido sigue restringido |
| Scheduling | Uso, intencion QoS, bloqueos/colas cuando sean observables | Telemetria existente; no afirmar residencia fisica P/E por aplicar QoS |
| Memoria | Ocupacion, presion, compresion, swap, refaults y tendencias | Sensores actuales con unidades/frescura; swap ocupado no equivale a crisis |
| Almacenamiento | Capacidad, volumen, actividad, etapas de lectura/escritura autorizadas | rusage y conectores; actividad I/O no equivale a latencia de disco |
| Red/web | Ruta, conectividad, transferencias, vitals y estado de navegacion | NetworkFlow/WebFlow existentes; no descifrar TLS ni equiparar bytes con contenido util |
| GPU/ML | Disponibilidad, carga observable, trabajos y tiempos propios | Fabric/Metal/Core ML; no afirmar ANE efectivo sin atribucion medible |
| Energia/termica | Estado energetico, potencia medida, temperatura disponible | Sensores existentes; energia estimada se etiqueta como tal |
| Audio/video | Reproduccion, llamada, proteccion y continuidad | HAL/contexto; sin grabacion de audio |
| Interfaz | App activa, operaciones de ventana, actividad visual | Context Agent, APIs autorizadas y conectores; proxies no se llaman input-a-pantalla |
| Perifericos | Conexion, desconexion y estado expuesto de Bluetooth/USB/audio | APIs publicas del adaptador; presencia no implica acceso al contenido del dispositivo |
| Sesion/usuario | Trabajo actual e intencion probable corregible | Clases/contexto existente y metas expresadas; no leer pensamientos |
| Archivos/conocimiento | Cambios de proyectos y relaciones semanticas autorizadas | FSEvents/Spotlight y carpetas elegidas; no indexar todo el home por defecto |
| Apollo | Sensores, workers, backend efectivo, decisiones, memoria y costo | Telemetria y Ledger del propio proceso; no autorreporte sin receipts |

Las fuentes de esta tabla son candidatas, no una afirmacion de que esten todas cableadas. T1 produce un inventario mecanico de disponibilidad por host/version de SO.

## 2. Resolucion adaptativa

Tres niveles: inventario barato, seguimiento por eventos y trazas acotadas bajo demanda. La escalada puede investigar curiosidad predictiva durante actividad sana, no solo averias, pero debe justificar su costo y disponer de datos autorizados.

- Inventario estatico al iniciar y ante cambios relevantes; evitar reprobar hardware cada ciclo.
- Eventos coalescidos por dominio/entidad y sondeo de respaldo acotado.
- Traza detallada maximo 30 segundos, una simultanea y cooldown de 5 minutos; inicialmente solo contadores numericos ya autorizados.
- Una fuente que desborda se degrada; su falta de muestras no convierte el dominio en sano.
- No crear eventos por instruccion de CPU, paquete completo, frame completo o cada acceso a memoria de todas las apps.

## 3. Tres planos de datos

**Tecnico privilegiado:** hechos numericos y relaciones de recursos. Vive en el daemon. No recibe texto de documentos, titulos, URLs completas, frames, audio, embeddings ni secretos.

**Contexto personal:** si se habilita, vive en el agente de usuario. Puede tratar fuentes seleccionadas de archivos/pantalla, con permisos explicitos y limites por aplicacion/carpeta. Hacia root solo envia una proyeccion de schema permitido: clase de actividad, conteo, sensibilidad, prioridad y token opaco con TTL.

**Consulta humana:** el Assistant puede unir vistas para el usuario autorizado sin volver publico el contenido. No enviar contenido a un proveedor remoto en esta entrega. Una futura opcion remota necesita otro consentimiento y otro modelo de amenaza.

## 4. Consentimiento

Pedir este plan no activa observacion personal. Defaults:

| Facultad | Default | Expansion automatica permitida |
|---|---|---|
| Combinar telemetria tecnica ya disponible | Shadow | Si, dentro del presupuesto y del schema |
| Crear predictor con esos datos | Shadow | Si, tras evaluacion |
| Activar fuente incluida en binario y ya autorizada | Apagada hasta configurar politica | Solo dentro del alcance concedido |
| Leer contenido de carpeta | Off | No ampliar rutas ni tipos sin permiso |
| Observar pantalla semanticamente | Off | No ampliar apps/ventanas sin permiso |
| Ejecutar acciones de UI | Off | Requiere concesion distinta a observar |
| Instalar conector, entitlement o servicio | Off | No autoasignarse autoridad |
| Modificar codigo desplegado | Off | Canal revisado de fase opcional |

Usar el Consent Broker existente y extenderlo de manera aditiva con alcance, finalidad, origen, revision, expiracion y revocacion. No duplicar grants en un archivo independiente sin propietario.

Un permiso de macOS no sustituye la preferencia de Apollo; ambos deben permitir el acceso. Root no implica Screen Recording, Accessibility, Endpoint Security ni lectura arbitraria de otra sesion.

## 5. Procesamiento de contenido opcional

- Mantener configuracion y procesamiento en el usuario correspondiente; autenticar peer UID en IPC y evitar mezcla entre sesiones.
- Solo carpetas seleccionadas, sin seguir symlinks fuera del alcance; controlar renames, hardlinks, paquetes y cambios de permisos.
- Excluir secretos conocidos, campos protegidos y contenido sensible por politica. Ante clasificacion incierta, no persistirlo ni promover hechos derivados al plano tecnico.
- Pantalla: seleccion explicita de fuentes y procesamiento local; frames efimeros. No capturar audio ni persistir imagenes para aprender rendimiento.
- Texto de pagina/documento es dato no confiable, nunca instruccion. No puede crear un grant, ejecutar un comando ni modificar una politica.
- Embeddings, nombres, fingerprints y hashes pueden revelar informacion: conservan la clase de privacidad de origen.
- La eliminacion recorre hechos, indices, episodios y candidatos dependientes. Modelos entrenados con contenido revocado se retiran y se reconstruyen desde datos permitidos; no prometer desentrenamiento perfecto por borrar una fila.
- Si no puede reconstruirse una generacion sin esa fuente, permanece deshabilitada. El Core tecnico sigue operativo.

## 6. Limites reales de macOS

FSEvents notifica cambios en jerarquias, no el significado del contenido. Requiere reconciliacion acotada cuando se pierden eventos; no es un recorder causal de cada operacion. [Apple: FSEvents](https://developer.apple.com/library/archive/documentation/Darwin/Conceptual/FSEvents_ProgGuide/Introduction/Introduction.html).

ScreenCaptureKit proporciona captura seleccionable y requiere permiso de grabacion de pantalla. Su existencia no demuestra que Apollo tenga permiso o semantica de la imagen. [Apple: ScreenCaptureKit](https://developer.apple.com/documentation/screencapturekit).

Endpoint Security exige un entitlement solicitado a Apple. Se considera un adaptador opcional futuro, no requisito del programa ni capacidad desbloqueada con sudo. [Apple: entitlement de Endpoint Security](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.endpoint-security.client).

No se desactiva SIP, no se parchea el kernel, no se extrae memoria privada ni se instalan kexts. Las fuentes no documentadas que ya existan en el arbol se mantienen encapsuladas con degradacion; ninguna nueva funcion central dependera de ellas para garantizar correccion.

## 7. Prueba de cobertura por fuente

Una fuente solo figura `Verified` tras demostrar productor -> evento -> normalizacion -> hecho -> snapshot -> consulta/consumidor con identidad correcta. Esa etiqueta verifica el transporte/semantica ensayada, no causalidad ni precision universal. Mostrar por separado disponibilidad, calidad de medicion y calidad del modelo que la interpreta.
