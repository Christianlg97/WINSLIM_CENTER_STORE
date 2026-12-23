//! La Microsoft Store, dentro de la tienda.
//!
//! El catálogo propio de WinSlimCenter cubre programas que se descargan de la
//! web de su autor. Lo que Microsoft publica en su tienda no está ahí, y hasta
//! ahora la única forma de instalarlo era abrir otra aplicación. Este módulo
//! trae ese catálogo dentro: busca en el mismo índice que `apps.microsoft.com`,
//! resuelve los paquetes reales que hay detrás de un producto y los descarga
//! por el canal por el que los sirve Windows Update.
//!
//! Un producto de la tienda es de una de dos clases, y se distinguen por cómo
//! empieza su identificador:
//!
//! * `9…` — una aplicación empaquetada (UWP/MSIX). No hay un enlace directo: se
//!   pide una cookie al servicio de entrega, se traduce el producto a una
//!   categoría de Windows Update, se le pregunta por sus paquetes y cada uno se
//!   canjea por una URL firmada y caducable. Las dependencias (frameworks) se
//!   instalan antes que la aplicación que las necesita.
//! * `XP…` — un instalador clásico (exe/msi). El propio producto suele traer la
//!   URL, y cuando no la trae se lee del manifiesto de paquetes.
//!
//! El canal (`ring`) elige qué versión publica Windows Update: la de tienda, la
//! de Release Preview o las de los anillos Insider. La arquitectura se detecta
//! por defecto de la máquina, porque un paquete ARM64 en un equipo x64 no falla
//! al descargarse, sino al final.

use crate::download::{self, DownloadFlags};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const MARKET: &str = "US";
const LOCALE: &str = "en-us";
const DEVICE_FAMILY: &str = "Windows.Desktop";

/// Con lo que se presenta la tienda ante los servicios de Microsoft. No es un
/// adorno: el servicio de entrega contesta de otra manera —o no contesta— a un
/// agente que no reconoce.
const MICROSOFT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; rv:107.0) Gecko/20100101 Firefox/107.0";

const API_TIMEOUT: Duration = Duration::from_secs(30);
const DETAILS_TTL: Duration = Duration::from_secs(600);
/// Los paquetes UWP se piden a través de una cookie con caducidad propia y las
/// URL firmadas duran poco, así que la lista se recuerda lo justo para que
/// abrir la ficha y pulsar «Instalar» no repita toda la conversación.
const PACKAGES_TTL: Duration = Duration::from_secs(300);

/// El prefijo con el que se nombran las tareas de descarga de la Microsoft
/// Store, para que no puedan chocar nunca con el `id` de una aplicación del
/// catálogo propio.
pub const TASK_PREFIX: &str = "msstore:";

/// El identificador de tarea que le corresponde a un producto.
pub fn task_id(product_id: &str) -> String {
    format!("{TASK_PREFIX}{}", product_id.to_uppercase())
}

// ---------------------------------------------------------------------------
// Canales, arquitecturas y clases de producto
// ---------------------------------------------------------------------------

/// Los canales de publicación, en el orden en el que se ofrecen.
pub const RINGS: [(&str, &str); 4] = [
    ("Retail", "Retail (Base)"),
    ("RP", "Release Preview"),
    ("WIS", "Insider Slow"),
    ("WIF", "Insider Fast"),
];

/// El canal estable que usa la Microsoft Store pública.
pub const DEFAULT_RING: &str = "Retail";

/// Estos componentes forman parte de la infraestructura de Microsoft Store.
/// Aunque sus bundles se pueden resolver desde Windows Update, registrarlos
/// directamente con Add-AppxPackage omite la adquisición y el despliegue que
/// coordina la fuente oficial `msstore` de Windows Package Manager.
const OFFICIAL_STORE_SYSTEM_PRODUCTS: [&str; 2] = ["9WZDNCRFJBMP", "9NBLGGH4LS1F"];

pub fn normalize_ring(ring: &str) -> &'static str {
    match ring.trim().to_ascii_uppercase().as_str() {
        "RETAIL" => "Retail",
        "RP" | "RELEASEPREVIEW" => "RP",
        "WIS" | "INSIDERSLOW" => "WIS",
        "WIF" | "INSIDERFAST" => "WIF",
        _ => DEFAULT_RING,
    }
}

/// La fuente `msstore` sólo publica el canal estable. Los anillos Insider
/// conservan la ruta de descarga directa porque WinGet no permite elegirlos.
pub fn uses_official_store_installer(product_id: &str, ring: &str) -> bool {
    normalize_ring(ring) == DEFAULT_RING
        && OFFICIAL_STORE_SYSTEM_PRODUCTS
            .iter()
            .any(|known| product_id.trim().eq_ignore_ascii_case(known))
}

pub fn ring_label(ring: &str) -> &'static str {
    let value = normalize_ring(ring);
    RINGS
        .iter()
        .find(|(id, _)| *id == value)
        .map(|(_, label)| *label)
        .unwrap_or("Retail (Base)")
}

/// La arquitectura de la máquina, tal y como la nombran los paquetes.
pub fn host_arch() -> &'static str {
    let reported = std::env::var("PROCESSOR_ARCHITEW6432")
        .or_else(|_| std::env::var("PROCESSOR_ARCHITECTURE"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    match reported.as_str() {
        "arm64" => "arm64",
        _ => "x64",
    }
}

/// Traduce la elección del usuario a la arquitectura con la que se filtra.
/// `auto` es la de la máquina y `all` no filtra nada.
pub fn resolve_arch(arch: &str) -> String {
    match arch.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => host_arch().to_string(),
        other => other.to_string(),
    }
}

/// Las dos clases de producto que la tienda sabe instalar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProductKind {
    Uwp,
    Win32,
}

impl ProductKind {
    pub fn from_product_id(product_id: &str) -> Option<Self> {
        let id = product_id.trim().to_uppercase();
        if id.starts_with('9') {
            Some(Self::Uwp)
        } else if id.starts_with("XP") {
            Some(Self::Win32)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Uwp => "uwp",
            Self::Win32 => "win32",
        }
    }
}

/// Deja un identificador tal y como lo esperan las APIs.
///
/// Lo que llega puede venir de un campo de texto, de una dirección de la tienda
/// o de una lista separada por comas; de todo eso sólo el primer identificador,
/// sin puntuación, significa algo.
pub fn normalize_product_id(raw: &str) -> Result<String, String> {
    let cleaned: String = raw
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == ',')
        .collect();
    let first = cleaned
        .split(',')
        .next()
        .unwrap_or_default()
        .trim()
        .to_uppercase();
    if first.is_empty() {
        return Err("No se indicó ningún producto de la Microsoft Store.".into());
    }
    if ProductKind::from_product_id(&first).is_none() {
        return Err(format!(
            "'{first}' no parece un identificador de producto de la Microsoft Store."
        ));
    }
    Ok(first)
}

/// El identificador que esconde una búsqueda, cuando lo hay.
///
/// Se admite pegar la dirección de la ficha en la web de Microsoft además del
/// identificador suelto: es lo que un usuario tiene a mano cuando llega desde
/// el navegador.
pub fn product_id_in_query(query: &str) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.to_lowercase().starts_with("http") {
        let parsed = url::Url::parse(trimmed).ok()?;
        if !parsed.host_str()?.contains("microsoft.com") {
            return None;
        }
        let last = parsed
            .path_segments()?
            .filter(|segment| !segment.is_empty())
            .next_back()?;
        return normalize_product_id(last).ok();
    }
    if trimmed.contains(char::is_whitespace) {
        return None;
    }
    normalize_product_id(trimmed).ok()
}

// ---------------------------------------------------------------------------
// Un árbol XML mínimo
// ---------------------------------------------------------------------------

/// Lo justo de XML para leer las respuestas del servicio de entrega.
///
/// Se construye un árbol en lugar de consumir el flujo de eventos porque las
/// respuestas traen dos listas que hay que cruzar por identificador —la de
/// archivos y la de identidades—, y recorrer el documento dos veces con un
/// lector de eventos sería más código y menos claro que esto.
pub mod xml {
    use quick_xml::events::{BytesStart, Event};

    #[derive(Debug, Default, Clone)]
    pub struct Node {
        pub name: String,
        pub attributes: Vec<(String, String)>,
        pub children: Vec<Node>,
        pub text: String,
    }

    impl Node {
        pub fn attr(&self, name: &str) -> Option<&str> {
            self.attributes
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }

        /// El primer hijo directo con ese nombre.
        pub fn child(&self, name: &str) -> Option<&Node> {
            self.children.iter().find(|child| child.name == name)
        }

        /// Todos los hijos directos con ese nombre.
        pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> {
            self.children.iter().filter(move |child| child.name == name)
        }

        /// Desciende por una cadena de hijos directos.
        pub fn path(&self, names: &[&str]) -> Option<&Node> {
            let mut current = self;
            for name in names {
                current = current.child(name)?;
            }
            Some(current)
        }

        /// El primer descendiente con ese nombre, a cualquier profundidad.
        pub fn find(&self, name: &str) -> Option<&Node> {
            if self.name == name {
                return Some(self);
            }
            self.children.iter().find_map(|child| child.find(name))
        }

        /// Todos los descendientes con ese nombre, a cualquier profundidad.
        pub fn find_all<'a>(&'a self, name: &str, found: &mut Vec<&'a Node>) {
            if self.name == name {
                found.push(self);
            }
            for child in &self.children {
                child.find_all(name, found);
            }
        }

        /// El texto del nodo y el de todo lo que cuelga de él.
        pub fn inner_text(&self) -> String {
            let mut text = self.text.clone();
            for child in &self.children {
                text.push_str(&child.inner_text());
            }
            text
        }

        /// El texto de un hijo directo, si existe y dice algo.
        pub fn text_of(&self, name: &str) -> Option<String> {
            let text = self.child(name)?.inner_text();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
    }

    /// El nombre sin su prefijo de espacio de nombres: `s:Envelope` es
    /// `Envelope`. Las respuestas usan varios prefijos para el mismo espacio y
    /// ninguno de ellos aporta nada a lo que se busca aquí.
    fn local_name(name: &str) -> &str {
        name.rsplit(':').next().unwrap_or(name)
    }

    fn resolve_entity(entity: &str) -> Option<String> {
        if let Some(number) = entity
            .strip_prefix("#x")
            .or_else(|| entity.strip_prefix("#X"))
        {
            return u32::from_str_radix(number, 16)
                .ok()
                .and_then(char::from_u32)
                .map(String::from);
        }
        if let Some(number) = entity.strip_prefix('#') {
            return number
                .parse::<u32>()
                .ok()
                .and_then(char::from_u32)
                .map(String::from);
        }
        quick_xml::escape::resolve_xml_entity(entity).map(String::from)
    }

    fn node_from(start: &BytesStart) -> Result<Node, String> {
        let raw_name = String::from_utf8_lossy(start.name().as_ref()).into_owned();
        let mut attributes = Vec::new();
        for attribute in start.attributes() {
            let attribute = attribute.map_err(|error| format!("Atributo XML ilegible: {error}"))?;
            let key = String::from_utf8_lossy(attribute.key.as_ref()).into_owned();
            let value = attribute
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(|error| format!("Valor de atributo XML ilegible: {error}"))?
                .into_owned();
            attributes.push((local_name(&key).to_string(), value));
        }
        Ok(Node {
            name: local_name(&raw_name).to_string(),
            attributes,
            children: Vec::new(),
            text: String::new(),
        })
    }

    fn close(open: &mut Vec<Node>, root: &mut Node, node: Node) {
        match open.last_mut() {
            Some(parent) => parent.children.push(node),
            None => root.children.push(node),
        }
    }

    fn append_text(open: &mut [Node], text: &str) {
        if let Some(node) = open.last_mut() {
            node.text.push_str(text);
        }
    }

    /// Construye el árbol de un documento.
    ///
    /// El lector va con las comprobaciones relajadas a propósito: lo que se le
    /// da es un fragmento reensamblado a partir de una respuesta SOAP, y tirar
    /// el documento entero por una etiqueta mal cerrada dejaría sin instalar
    /// una aplicación que se descarga perfectamente.
    pub fn parse(source: &str) -> Result<Node, String> {
        let mut reader = quick_xml::Reader::from_str(source);
        let config = reader.config_mut();
        config.check_end_names = false;
        config.allow_unmatched_ends = true;
        config.allow_dangling_amp = true;

        let mut root = Node {
            name: "#document".into(),
            ..Node::default()
        };
        let mut open: Vec<Node> = Vec::new();

        loop {
            match reader
                .read_event()
                .map_err(|error| format!("Respuesta XML ilegible: {error}"))?
            {
                Event::Eof => break,
                Event::Start(start) => open.push(node_from(&start)?),
                Event::Empty(start) => {
                    let node = node_from(&start)?;
                    close(&mut open, &mut root, node);
                }
                Event::End(_) => {
                    if let Some(node) = open.pop() {
                        close(&mut open, &mut root, node);
                    }
                }
                Event::Text(text) => {
                    let decoded = text
                        .decode()
                        .map_err(|error| format!("Texto XML ilegible: {error}"))?;
                    append_text(&mut open, &decoded);
                }
                Event::CData(data) => {
                    let decoded = data
                        .decode()
                        .map_err(|error| format!("Sección CDATA ilegible: {error}"))?;
                    append_text(&mut open, &decoded);
                }
                Event::GeneralRef(entity) => {
                    let name = entity
                        .decode()
                        .map_err(|error| format!("Entidad XML ilegible: {error}"))?;
                    if let Some(resolved) = resolve_entity(&name) {
                        append_text(&mut open, &resolved);
                    }
                }
                _ => {}
            }
        }

        // Lo que quedara abierto al terminar se cierra por orden, para que un
        // documento truncado conserve todo lo que sí llegó.
        while let Some(node) = open.pop() {
            close(&mut open, &mut root, node);
        }
        Ok(root)
    }
}

// ---------------------------------------------------------------------------
// Huellas
// ---------------------------------------------------------------------------

/// SHA-1, escrito aquí porque es lo único que queda del algoritmo en el
/// proyecto: los paquetes UWP siguen publicando su `Digest` con él, aunque
/// desde hace años lo acompañen de un SHA-256 en `AdditionalDigest`. Se
/// prefiere el segundo siempre que esté; esto existe para no dejar sin
/// comprobar los paquetes que sólo traen el primero.
fn sha1_bytes(data: &[u8]) -> [u8; 20] {
    let mut state: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut message = data.to_vec();
    let bit_length = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_length.to_be_bytes());

    for block in message.chunks_exact(64) {
        let mut words = [0u32; 80];
        for (index, word) in block.chunks_exact(4).enumerate() {
            words[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..80 {
            words[index] =
                (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16])
                    .rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (index, word) in words.iter().enumerate() {
            let (mixed, constant) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999_u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(mixed)
                .wrapping_add(e)
                .wrapping_add(constant)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
    }

    let mut digest = [0u8; 20];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn is_hex_digest(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn decode_expected_digest(expected: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    let trimmed = expected.trim();
    [
        &base64::engine::general_purpose::STANDARD,
        &base64::engine::general_purpose::STANDARD_NO_PAD,
        &base64::engine::general_purpose::URL_SAFE,
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ]
    .iter()
    .find_map(|engine| engine.decode(trimmed).ok())
}

/// Comprueba que un archivo descargado es el que la tienda dijo que era.
///
/// Los dos formatos en los que llega la huella conviven: el catálogo Win32 la
/// da ya en hexadecimal y el de paquetes UWP en base64, así que se acepta la
/// que venga y se compara por bytes.
pub fn verify_digest(path: &Path, expected: &str, algorithm: &str) -> Result<bool, String> {
    let expected = expected.trim();
    if expected.is_empty() {
        return Ok(false);
    }
    let data = std::fs::read(path).map_err(|error| {
        format!(
            "No se pudo leer {} para comprobarlo: {error}",
            path.display()
        )
    })?;

    let normalized = algorithm.trim().to_ascii_uppercase().replace('-', "");
    let actual: Vec<u8> = match normalized.as_str() {
        "SHA1" => sha1_bytes(&data).to_vec(),
        "SHA256" => {
            use sha2::Digest;
            sha2::Sha256::digest(&data).to_vec()
        }
        _ => return Ok(false),
    };

    if is_hex_digest(expected) {
        return Ok(hex(&actual).eq_ignore_ascii_case(expected));
    }
    Ok(decode_expected_digest(expected).is_some_and(|bytes| bytes == actual))
}

// ---------------------------------------------------------------------------
// Direcciones
// ---------------------------------------------------------------------------

fn search_url(query: &str) -> String {
    format!(
        "https://apps.microsoft.com/api/products/search?gl={MARKET}&hl={LOCALE}&query={}\
&mediaType=all&age=all&price=all&category=all&subscription=all",
        urlencoding(query)
    )
}

fn details_url(product_id: &str) -> String {
    format!(
        "https://apps.microsoft.com/api/ProductsDetails/GetProductDetailsById/{product_id}\
?gl={MARKET}&hl={LOCALE}"
    )
}

fn category_url(product_id: &str) -> String {
    format!(
        "https://storeedgefd.dsx.mp.microsoft.com/v9.0/products/{product_id}\
?market={MARKET}&locale={LOCALE}&deviceFamily={DEVICE_FAMILY}"
    )
}

fn manifest_url(product_id: &str) -> String {
    format!(
        "https://storeedgefd.dsx.mp.microsoft.com/v9.0/packageManifests/{product_id}?Market={MARKET}"
    )
}

fn fe3_url(secured: bool) -> &'static str {
    if secured {
        "https://fe3.delivery.mp.microsoft.com/ClientWebService/client.asmx/secured"
    } else {
        "https://fe3.delivery.mp.microsoft.com/ClientWebService/client.asmx"
    }
}

/// Codifica un término de búsqueda para llevarlo en la dirección. Sólo se
/// necesita para esto, y traer un codificador entero por una consulta de texto
/// no compensa.
fn urlencoding(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(*byte as char)
            }
            b' ' => encoded.push_str("%20"),
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    encoded
}

// ---------------------------------------------------------------------------
// Conversación con los servicios
// ---------------------------------------------------------------------------

/// La raíz con la que Microsoft firma su servicio de entrega.
///
/// El resto de la tienda habla con servidores cuyo certificado cuelga de una
/// autoridad pública —DigiCert—, y con esos el juego de raíces con el que se
/// compila el cliente basta. `fe3.delivery.mp.microsoft.com` no: presenta un
/// certificado de la PKI propia de Microsoft, la misma con la que se firma
/// Windows Update, cuya raíz Windows trae en su almacén pero que nunca ha
/// estado en el juego de raíces públicas. Sin ella la conversación no llega
/// ni a empezar —`invalid peer certificate: UnknownIssuer`— y ninguna
/// aplicación de la tienda se puede instalar.
///
/// Se añade a las públicas, no las sustituye. Es una raíz autofirmada de
/// Microsoft Corporation, válida hasta 2036, con huella SHA-1
/// `8F43288AD272F3103B6FB1428485EA3014C0BCFE`.
///
/// La comparte el cliente general de descargas: los enlaces que devuelve el
/// servicio de entrega apuntan hoy a un CDN con certificado público, pero son
/// del mismo dominio y nada garantiza que sigan estándolo.
pub const MICROSOFT_UPDATE_ROOT: &str = include_str!("../certs/microsoft_update_root_2011.pem");

/// La raíz de arriba, lista para dársela a un cliente HTTP.
pub fn microsoft_update_root() -> Result<reqwest::Certificate, String> {
    reqwest::Certificate::from_pem(MICROSOFT_UPDATE_ROOT.as_bytes())
        .map_err(|error| format!("El certificado raíz de Windows Update no se pudo leer: {error}"))
}

static HTTP_CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
    std::sync::OnceLock::new();

/// El cliente con el que se habla con Microsoft.
///
/// Propio y no el general de la tienda por la raíz de arriba, y de paso porque
/// el agente con el que se presenta es otro: los servicios de la tienda
/// contestan de distinta manera —o no contestan— a un agente que no reconocen.
fn client() -> Result<&'static reqwest::Client, String> {
    HTTP_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(MICROSOFT_USER_AGENT)
                .add_root_certificate(microsoft_update_root()?)
                .connect_timeout(Duration::from_secs(10))
                // Una conexión que alguien cerró por el camino sin avisar no se
                // reutiliza: se descubre con un ping y se descarta antes de
                // mandarle la siguiente consulta, que se quedaría esperando.
                .pool_idle_timeout(Duration::from_secs(30))
                .tcp_keepalive(Duration::from_secs(15))
                .http2_keep_alive_interval(Duration::from_secs(10))
                .http2_keep_alive_timeout(Duration::from_secs(5))
                .http2_keep_alive_while_idle(true)
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// El error con todo lo que lo causó.
///
/// `reqwest` resume cualquier fallo de conexión como «error sending request for
/// url», que en un aviso al usuario no dice nada y en un informe de fallo,
/// menos. La causa real —el certificado, el DNS, el cortafuegos— está una capa
/// más abajo y es la única parte accionable.
fn describe(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(&format!(": {cause_text}"));
        }
        source = cause.source();
    }
    text
}

/// Una consulta tarda de más a partir de aquí, y el registro lo dice.
const SLOW_REQUEST: Duration = Duration::from_secs(4);

/// Una consulta a Microsoft, de principio a fin: cabeceras y cuerpo.
///
/// El plazo cubría sólo la llegada de las cabeceras. Una respuesta que se
/// quedaba a medias —una conexión reutilizada que alguien cortó por el camino—
/// tenía a la comprobación de actualizaciones esperando hasta minuto y medio
/// sin un error que contar ni una línea en el registro. Ahora cada intento
/// tiene la mitad del plazo para terminar entero y, si se cuelga o pierde la
/// conexión, se repite una vez: el segundo abre otra y suele contestar en
/// milisegundos. Todo lo que pasa por aquí son consultas, nunca cambios, así
/// que repetirlas no tiene consecuencias.
async fn exchange(
    service: &str,
    what: &str,
    request: impl Fn() -> Result<reqwest::RequestBuilder, String>,
) -> Result<(reqwest::StatusCode, String), String> {
    const ATTEMPTS: u32 = 2;
    let mut failure = String::new();
    for attempt in 1..=ATTEMPTS {
        let started = Instant::now();
        let builder = request()?;
        let outcome = tokio::time::timeout(API_TIMEOUT / ATTEMPTS, async {
            let response = builder.send().await?;
            let status = response.status();
            Ok::<_, reqwest::Error>((status, response.text().await?))
        })
        .await;
        let elapsed = started.elapsed();
        if elapsed >= SLOW_REQUEST {
            crate::logger::warn(
                "msstore",
                format!(
                    "Consulta lenta al {what}: intento {attempt}, {} ms",
                    elapsed.as_millis()
                ),
            );
        }
        match outcome {
            Ok(Ok(answer)) => return Ok(answer),
            Ok(Err(error)) => failure = format!("No se pudo {what}: {}", describe(&error)),
            Err(_) => failure = format!("{service} no contestó a tiempo al {what}."),
        }
    }
    Err(failure)
}

async fn get_json(url: &str, what: &str) -> Result<Value, String> {
    let (status, body) = exchange("La Microsoft Store", what, || {
        Ok(client()?.get(url).header("accept", "application/json"))
    })
    .await?;
    if !status.is_success() {
        return Err(format!(
            "La Microsoft Store respondió {} al {what}.",
            status.as_u16()
        ));
    }
    serde_json::from_str(&body).map_err(|error| format!("Respuesta inesperada al {what}: {error}"))
}

async fn post_soap(url: &str, body: String, what: &str) -> Result<String, String> {
    let (status, text) = exchange("El servicio de entrega", what, || {
        Ok(client()?
            .post(url)
            .header("accept", "*/*")
            .header("content-type", "application/soap+xml")
            .body(body.clone()))
    })
    .await?;
    if !status.is_success() {
        return Err(format!(
            "El servicio de entrega respondió {} al {what}.",
            status.as_u16()
        ));
    }
    Ok(text)
}

// ---------------------------------------------------------------------------
// Búsqueda y ficha
// ---------------------------------------------------------------------------

/// Un resultado de búsqueda, ya reducido a lo que la tienda pinta en una
/// tarjeta.
#[derive(Debug, Clone, Serialize)]
pub struct StoreProduct {
    pub product_id: String,
    pub kind: &'static str,
    pub title: String,
    pub description: String,
    pub publisher: String,
    pub icon_url: Option<String>,
    pub price: String,
    pub family: Option<String>,
    /// Los paquetes que este producto instala. Vienen en la propia respuesta de
    /// la búsqueda, y son lo que permite saber si la aplicación ya está puesta
    /// sin preguntarle nada más a nadie.
    pub package_families: Vec<String>,
    pub installed: bool,
    pub installed_version: Option<String>,
    pub can_uninstall: bool,
    /// La familia concreta que el equipo tiene instalada, de entre las que el
    /// producto publica.
    pub installed_family: Option<String>,
}

fn text_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Los iconos llegan a veces como una ruta sin esquema, y a veces sin ella pero
/// con una imagen equivalente en `previews`.
fn icon_of(value: &Value) -> Option<String> {
    let direct = text_field(value, "iconUrl").or_else(|| text_field(value, "pdpImageUrl"));
    let candidate = direct.or_else(|| {
        value
            .get("previews")
            .and_then(Value::as_array)
            .and_then(|previews| previews.iter().find_map(|preview| text_field(preview, "url")))
    })?;
    Some(if candidate.starts_with("//") {
        format!("https:{candidate}")
    } else {
        candidate
    })
}

/// Las familias de paquetes que publica un producto, como llegan tanto en los
/// resultados de búsqueda como en la ficha.
fn package_families_of(value: &Value) -> Vec<String> {
    ["packageFamilyNames", "PackageFamilyNames"]
        .iter()
        .filter_map(|key| value.get(*key))
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|family| !family.is_empty())
        .map(str::to_string)
        .collect()
}

fn product_from(value: &Value) -> Option<StoreProduct> {
    let product_id = text_field(value, "productId")
        .or_else(|| text_field(value, "ProductId"))?
        .to_uppercase();
    let kind = ProductKind::from_product_id(&product_id)?;
    let package_families = package_families_of(value);
    // Lo que se aprende aquí sirve después para reconocer un paquete instalado
    // sin volver a preguntar quién lo publica.
    let brief = ProductBrief {
        product_id: product_id.clone(),
        title: text_field(value, "title").or_else(|| text_field(value, "Title")),
        icon_url: icon_of(value),
    };
    for family in &package_families {
        remember_family(family, brief.clone());
    }
    Some(StoreProduct {
        product_id,
        kind: kind.as_str(),
        title: text_field(value, "title").unwrap_or_else(|| "Sin título".into()),
        description: text_field(value, "description").unwrap_or_default(),
        publisher: text_field(value, "publisherName").unwrap_or_default(),
        icon_url: icon_of(value),
        price: text_field(value, "displayPrice").unwrap_or_else(|| "Free".into()),
        family: text_field(value, "productFamilyName"),
        package_families,
        installed: false,
        installed_version: None,
        can_uninstall: false,
        installed_family: None,
    })
}

/// Marca los productos que este equipo ya tiene puestos.
///
/// Es una comprobación local contra lo que Windows tiene registrado: la
/// búsqueda ya trae las familias de cada resultado, así que saber cuáles están
/// instaladas no cuesta ni un viaje más a la red.
pub fn annotate_installed(products: &mut [StoreProduct]) {
    if products.is_empty() {
        return;
    }
    annotate_installed_with(products, &installed_apps());
}

fn index_by_family(installed: &[InstalledApp]) -> HashMap<String, &InstalledApp> {
    let mut index = HashMap::with_capacity(installed.len());
    for app in installed {
        // Si Windows devuelve dos variantes, conservar la primera como en find.
        index.entry(app.family.to_ascii_lowercase()).or_insert(app);
    }
    index
}

fn annotate_installed_with(products: &mut [StoreProduct], installed: &[InstalledApp]) {
    if installed.is_empty() {
        return;
    }
    let index = index_by_family(installed);
    for product in products.iter_mut() {
        let Some(app) = product
            .package_families
            .iter()
            .find_map(|family| index.get(&family.to_ascii_lowercase()))
        else {
            continue;
        };
        product.installed = true;
        product.installed_version = Some(app.version.clone());
        product.can_uninstall = app.can_uninstall;
        product.installed_family = Some(app.family.clone());
    }
}

/// `true` cuando el producto puede instalarse sin pasar por caja.
///
/// La tienda no sabe comprar nada, así que un resultado de pago sólo sería una
/// tarjeta que falla al pulsarla.
fn is_free(product: &StoreProduct) -> bool {
    let price = product.price.trim();
    price.eq_ignore_ascii_case("free") || price.eq_ignore_ascii_case("gratis") || price.is_empty()
}

/// Busca en el catálogo de Microsoft y devuelve sólo lo que se puede instalar.
pub async fn search(query: &str) -> Result<Vec<StoreProduct>, String> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let response = get_json(&search_url(query), "buscar en la Microsoft Store").await?;

    let mut products = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for key in ["highlightedList", "productsList"] {
        let Some(list) = response.get(key).and_then(Value::as_array) else {
            continue;
        };
        for entry in list {
            let Some(product) = product_from(entry) else {
                continue;
            };
            if !is_free(&product) || !seen.insert(product.product_id.clone()) {
                continue;
            }
            products.push(product);
        }
    }
    annotate_installed(&mut products);
    Ok(products)
}

static DETAILS_CACHE: Mutex<Option<HashMap<String, (Instant, Value)>>> = Mutex::new(None);

fn cached_details(product_id: &str) -> Option<Value> {
    let mut cache = DETAILS_CACHE.lock();
    let entries = cache.get_or_insert_with(HashMap::new);
    entries.retain(|_, (stored, _)| stored.elapsed() < DETAILS_TTL);
    entries.get(product_id).map(|(_, value)| value.clone())
}

fn remember_details(product_id: &str, details: &Value) {
    let mut cache = DETAILS_CACHE.lock();
    cache
        .get_or_insert_with(HashMap::new)
        .insert(product_id.to_string(), (Instant::now(), details.clone()));
}

/// La ficha completa de un producto, tal y como la sirve Microsoft.
///
/// Se devuelve el JSON entero: la interfaz elige qué enseñar y así un campo
/// nuevo no obliga a tocar el backend.
pub async fn details(product_id: &str) -> Result<Value, String> {
    let product_id = normalize_product_id(product_id)?;
    if let Some(cached) = cached_details(&product_id) {
        return Ok(cached);
    }
    let details = get_json(
        &details_url(&product_id),
        "consultar la ficha del producto",
    )
    .await?;
    remember_details(&product_id, &details);
    Ok(details)
}

/// La misma tarjeta que devuelve una búsqueda, para un producto que ya se
/// conoce por su identificador.
///
/// Es lo que necesita quien llega pegando la dirección de la ficha en lugar de
/// buscando un nombre: la tienda le enseña el mismo resultado que si lo hubiera
/// encontrado por su cuenta.
pub async fn product_summary(product_id: &str) -> Result<StoreProduct, String> {
    let product_id = normalize_product_id(product_id)?;
    let details = details(&product_id).await?;
    let product = product_from(&details).or_else(|| {
        // La ficha no siempre repite el identificador con el que se pidió.
        let mut with_id = details.clone();
        if let Some(object) = with_id.as_object_mut() {
            object.insert("productId".into(), Value::String(product_id.clone()));
        }
        product_from(&with_id)
    });
    let mut product = [product
        .ok_or_else(|| format!("La Microsoft Store no tiene una ficha de {product_id}."))?];
    annotate_installed(&mut product);
    let [product] = product;
    Ok(product)
}

// ---------------------------------------------------------------------------
// Paquetes
// ---------------------------------------------------------------------------

/// Un archivo concreto que hay que descargar e instalar.
#[derive(Debug, Clone, Serialize)]
pub struct StorePackage {
    pub product_id: String,
    pub kind: &'static str,
    /// Un framework del que depende la aplicación. Se instala antes que ella.
    pub is_dependency: bool,
    /// La dirección, cuando el catálogo ya la trae (Win32).
    pub uri: String,
    pub arch: String,
    pub file_name: String,
    pub file_type: String,
    pub size: u64,
    /// Con la que se comprueba lo descargado: SHA-256 cuando Microsoft lo
    /// publica, y el SHA-1 histórico cuando es lo único que hay.
    pub digest: Option<String>,
    pub digest_algorithm: Option<String>,
    /// La del atributo `Digest`, siempre SHA-1, que es con la que el servicio de
    /// entrega nombra este archivo entre los que devuelve. No sirve para
    /// comprobar nada —para eso está `digest`—, sirve para saber cuál de los
    /// enlaces es el nuestro.
    pub file_digest: Option<String>,
    /// La identidad con la que se canjea la dirección de descarga (UWP).
    pub update_id: Option<String>,
    pub revision_number: Option<String>,
    /// Los modificadores con los que el instalador clásico se ejecuta callado.
    pub silent_args: Option<String>,
}

impl StorePackage {
    /// El nombre con el que se guarda en disco, con su extensión.
    pub fn stored_name(&self) -> String {
        let name = if self.file_name.trim().is_empty() {
            format!("package_{}", self.product_id)
        } else {
            self.file_name.trim().to_string()
        };
        if name.to_lowercase().ends_with(&format!(".{}", self.file_type.to_lowercase())) {
            name
        } else {
            format!("{name}.{}", self.file_type)
        }
    }

    pub fn has_digest(&self) -> bool {
        self.digest.as_deref().is_some_and(|d| !d.trim().is_empty())
            && self
                .digest_algorithm
                .as_deref()
                .is_some_and(|a| !a.trim().is_empty())
    }
}

/// Las arquitecturas conocidas, en el orden en el que se buscan dentro del
/// nombre de un paquete. `arm64` va antes que `arm` porque el segundo es
/// prefijo del primero.
const KNOWN_ARCHITECTURES: [&str; 5] = ["x86", "x64", "arm64", "arm", "neutral"];

/// La arquitectura que anuncia el nombre de un paquete.
pub fn architecture_in(name: &str) -> &'static str {
    let lowered = name.to_lowercase();
    for arch in KNOWN_ARCHITECTURES {
        if lowered.contains(arch) {
            return arch;
        }
    }
    "neutral"
}

/// Se queda con los paquetes que este equipo puede instalar.
///
/// Un framework de 32 bits acompaña legítimamente a una aplicación de 64: no es
/// la arquitectura del equipo, pero sin él la aplicación no arranca.
pub fn filter_by_arch(packages: Vec<StorePackage>, arch: &str) -> Vec<StorePackage> {
    if arch.eq_ignore_ascii_case("all") {
        return packages;
    }
    let wanted = resolve_arch(arch);
    packages
        .into_iter()
        .filter(|package| {
            let package_arch = package.arch.to_lowercase();
            if package_arch == "neutral" || package_arch == wanted {
                return true;
            }
            package.is_dependency
                && ((wanted == "x64" && package_arch == "x86")
                    || (wanted == "arm64" && package_arch == "arm"))
        })
        .collect()
}

/// De los instaladores clásicos que valen para este equipo, uno.
///
/// Un producto UWP se instala con todos sus paquetes —la aplicación y los
/// frameworks de los que depende—, pero un producto Win32 es un instalador: si
/// el manifiesto publica dos que encajan, ejecutarlos ambos son dos asistentes
/// seguidos para instalar una sola aplicación. Se prefiere el de la
/// arquitectura pedida, y el que sirve para cualquiera como recambio.
pub fn best_win32(packages: Vec<StorePackage>, wanted: &str) -> Vec<StorePackage> {
    if packages.len() <= 1 {
        return packages;
    }
    let chosen = packages
        .iter()
        .find(|package| package.arch.eq_ignore_ascii_case(wanted))
        .or_else(|| packages.iter().find(|package| package.arch == "neutral"))
        .cloned();
    match chosen {
        Some(package) => vec![package],
        None => packages.into_iter().take(1).collect(),
    }
}

/// Ordena la instalación: primero las dependencias, después la aplicación.
pub fn install_order(packages: &[StorePackage]) -> Vec<StorePackage> {
    let mut ordered: Vec<StorePackage> = packages
        .iter()
        .filter(|package| package.is_dependency)
        .cloned()
        .collect();
    ordered.extend(
        packages
            .iter()
            .filter(|package| !package.is_dependency)
            .cloned(),
    );
    ordered
}

static COOKIE: Mutex<Option<String>> = Mutex::new(None);
static PACKAGES_CACHE: Mutex<Option<HashMap<String, (Instant, Vec<StorePackage>)>>> =
    Mutex::new(None);

fn packages_key(product_id: &str, ring: &str) -> String {
    format!("{product_id}-{ring}")
}

fn cached_packages(key: &str) -> Option<Vec<StorePackage>> {
    let mut cache = PACKAGES_CACHE.lock();
    let entries = cache.get_or_insert_with(HashMap::new);
    entries.retain(|_, (stored, _)| stored.elapsed() < PACKAGES_TTL);
    entries.get(key).map(|(_, packages)| packages.clone())
}

fn remember_packages(key: &str, packages: &[StorePackage]) {
    PACKAGES_CACHE
        .lock()
        .get_or_insert_with(HashMap::new)
        .insert(key.to_string(), (Instant::now(), packages.to_vec()));
}

/// Olvida la sesión con el servicio de entrega.
///
/// La cookie caduca sin avisar y el síntoma es una respuesta vacía, no un
/// error: cuando eso ocurre se tira y se pide otra antes de reintentar.
pub fn forget_session() {
    *COOKIE.lock() = None;
    *PACKAGES_CACHE.lock() = None;
}

async fn cookie() -> Result<String, String> {
    if let Some(cookie) = COOKIE.lock().clone() {
        return Ok(cookie);
    }
    let response = post_soap(
        fe3_url(false),
        crate::msstore_soap::COOKIE.to_string(),
        "abrir sesión con el servicio de entrega",
    )
    .await?;
    let document = xml::parse(&response)?;
    let encrypted = document
        .find("EncryptedData")
        .map(|node| node.inner_text().trim().to_string())
        .filter(|text| !text.is_empty())
        .ok_or("El servicio de entrega no devolvió una sesión utilizable.")?;
    *COOKIE.lock() = Some(encrypted.clone());
    Ok(encrypted)
}

/// Las categorías ya conocidas, por producto. Un producto no cambia de categoría,
/// y sin esto cada comprobación de actualizaciones volvía a preguntarla para
/// cada aplicación instalada en cuanto caducaba la lista de paquetes.
static CATEGORIES: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// La categoría de Windows Update que corresponde a un producto de la tienda.
async fn category_of(product_id: &str) -> Result<String, String> {
    if let Some(category) = CATEGORIES
        .lock()
        .as_ref()
        .and_then(|known| known.get(product_id).cloned())
    {
        return Ok(category);
    }
    let category = fetch_category(product_id).await?;
    CATEGORIES
        .lock()
        .get_or_insert_with(HashMap::new)
        .insert(product_id.to_string(), category.clone());
    Ok(category)
}

async fn fetch_category(product_id: &str) -> Result<String, String> {
    let response = get_json(
        &category_url(product_id),
        "identificar el paquete del producto",
    )
    .await?;

    let skus = response
        .get("Payload")
        .and_then(|payload| payload.get("Skus"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for sku in skus {
        let is_full = sku
            .get("SkuType")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("full"));
        if !is_full {
            continue;
        }
        // `FulfillmentData` viaja como un JSON dentro de otro JSON, en texto.
        let Some(raw) = sku.get("FulfillmentData") else {
            continue;
        };
        let fulfillment: Value = match raw {
            Value::String(text) => serde_json::from_str(text).unwrap_or(Value::Null),
            other => other.clone(),
        };
        if let Some(category) = fulfillment
            .get("WuCategoryId")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
        {
            return Ok(category.to_string());
        }
    }

    Err(format!(
        "El producto {product_id} no publica un paquete instalable para Windows."
    ))
}

/// La huella preferida de un archivo: SHA-256 cuando lo hay, y el SHA-1
/// histórico cuando es lo único publicado.
fn preferred_digest(file: &xml::Node) -> (Option<String>, Option<String>) {
    let mut fallback: Option<(String, String)> = None;
    for additional in file.children_named("AdditionalDigest") {
        let algorithm = additional.attr("Algorithm").unwrap_or_default().to_string();
        let value = additional.inner_text().trim().to_string();
        if value.is_empty() {
            continue;
        }
        if algorithm.to_uppercase().replace('-', "").contains("SHA256") {
            return (Some(value), Some(algorithm));
        }
        fallback.get_or_insert((value, algorithm));
    }
    if let Some((value, algorithm)) = fallback {
        return (Some(value), Some(algorithm));
    }
    (
        file.attr("Digest").map(str::to_string),
        file.attr("DigestAlgorithm").map(str::to_string),
    )
}

/// Un paquete tal y como sale de la respuesta, antes de quedarse sólo con el
/// más reciente de cada identidad.
struct UwpCandidate {
    package: StorePackage,
    identity_name: Option<String>,
    modified: Option<String>,
    /// `PackageRank`: el orden en que la tienda prefiere sus publicaciones.
    rank: Option<u64>,
}

/// Lee la lista de paquetes de una respuesta de `SyncUpdates`.
///
/// La respuesta trae la información partida en dos: `ExtendedUpdateInfo` sabe
/// qué archivos hay y `NewUpdates` sabe con qué identidad se piden y para qué
/// arquitectura son. Se cruzan por el identificador de actualización.
pub fn parse_package_list(xml_text: &str, product_id: &str) -> Result<Vec<StorePackage>, String> {
    // El XML interesante viaja escapado dentro del sobre SOAP.
    let unescaped = xml_text.replace("&lt;", "<").replace("&gt;", ">");
    let document = xml::parse(&unescaped)?;
    let Some(result) = document.find("SyncUpdatesResult") else {
        return Ok(Vec::new());
    };

    let mut candidates: HashMap<String, UwpCandidate> = HashMap::new();

    if let Some(updates) = result.path(&["ExtendedUpdateInfo", "Updates"]) {
        for update in updates.children_named("Update") {
            let Some(id) = update.text_of("ID") else {
                continue;
            };
            let Some(payload) = update.child("Xml") else {
                continue;
            };
            let Some(files) = payload.child("Files") else {
                continue;
            };

            let properties = payload.child("ExtendedProperties");
            let is_framework = properties
                .and_then(|node| node.attr("IsAppxFramework"))
                .is_some_and(|value| value.eq_ignore_ascii_case("true"));
            let identity_name = properties
                .and_then(|node| node.attr("PackageIdentityName"))
                .map(str::to_string);

            for file in files.children_named("File") {
                let Some(file_name) = file.attr("FileName") else {
                    continue;
                };
                let Some(package_full_name) = file.attr("InstallerSpecificIdentifier") else {
                    continue;
                };
                let file_type = file_name.rsplit('.').next().unwrap_or("appx").to_string();
                // Los paquetes cifrados (`.eappx`, `.emsix`) no se pueden
                // instalar fuera de la tienda de Windows: descargarlos sería
                // gastar el ancho de banda para nada.
                if file_type.to_lowercase().starts_with('e') {
                    continue;
                }

                let (digest, digest_algorithm) = preferred_digest(file);
                candidates.insert(
                    id.clone(),
                    UwpCandidate {
                        package: StorePackage {
                            product_id: product_id.to_string(),
                            kind: ProductKind::Uwp.as_str(),
                            is_dependency: is_framework,
                            uri: String::new(),
                            arch: "neutral".into(),
                            file_name: package_full_name.to_string(),
                            file_type,
                            size: file
                                .attr("Size")
                                .and_then(|value| value.parse::<u64>().ok())
                                .unwrap_or(0),
                            digest,
                            digest_algorithm,
                            file_digest: file.attr("Digest").map(str::to_string),
                            update_id: None,
                            revision_number: None,
                            silent_args: None,
                        },
                        identity_name: identity_name.clone(),
                        modified: file.attr("Modified").map(str::to_string),
                        rank: None,
                    },
                );
                break;
            }
        }
    }

    if let Some(new_updates) = result.child("NewUpdates") {
        for info in new_updates.children_named("UpdateInfo") {
            let Some(id) = info.text_of("ID") else {
                continue;
            };
            if !candidates.contains_key(&id) {
                continue;
            }
            let Some(payload) = info.child("Xml") else {
                continue;
            };
            let Some(identity) = payload.child("UpdateIdentity") else {
                continue;
            };

            let moniker = payload
                .path(&[
                    "ApplicabilityRules",
                    "Metadata",
                    "AppxPackageMetadata",
                    "AppxMetadata",
                ])
                .and_then(|node| node.attr("PackageMoniker"))
                .map(str::to_string);

            // La publicidad viaja en el mismo paquete que la aplicación y no es
            // parte de ella.
            if moniker
                .as_deref()
                .is_some_and(|value| value.starts_with("Microsoft.Advertising"))
            {
                candidates.remove(&id);
                continue;
            }

            let Some(candidate) = candidates.get_mut(&id) else {
                continue;
            };
            candidate.package.update_id =
                identity.attr("UpdateID").map(str::to_string);
            candidate.package.revision_number =
                identity.attr("RevisionNumber").map(str::to_string);
            candidate.rank = payload
                .child("Properties")
                .and_then(|node| node.attr("PackageRank"))
                .and_then(|value| value.trim().parse().ok());
            if let Some(moniker) = moniker.as_deref() {
                candidate.package.arch = architecture_in(moniker).to_string();
                candidate.package.file_name = moniker.to_string();
            }
        }
    }

    Ok(latest_of_each(candidates))
}

/// De cada aplicación y arquitectura, la versión publicada más recientemente.
///
/// La respuesta arrastra versiones antiguas del mismo paquete. Instalar la que
/// llegara primero sería instalar cualquiera de ellas.
fn latest_of_each(candidates: HashMap<String, UwpCandidate>) -> Vec<StorePackage> {
    let mut latest: HashMap<String, UwpCandidate> = HashMap::new();
    for candidate in candidates.into_values() {
        // Sin identidad ni dirección de descarga no hay nada que instalar.
        if candidate.package.update_id.is_none() {
            continue;
        }
        let Some(identity_name) = candidate.identity_name.clone() else {
            continue;
        };
        let key = format!("{identity_name}-{}", candidate.package.arch);
        match latest.get(&key) {
            None => {
                latest.insert(key, candidate);
            }
            Some(existing) => {
                if is_newer(&candidate, existing) {
                    latest.insert(key, candidate);
                }
            }
        }
    }
    let mut packages: Vec<StorePackage> = latest
        .into_values()
        .map(|candidate| candidate.package)
        .collect();
    packages.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    packages
}

/// Cuál de dos publicaciones del mismo paquete es la que hay que instalar.
///
/// Manda `PackageRank`, el orden en que la propia tienda prefiere las
/// publicaciones de un producto. Ni la fecha ni la versión valen por sí solas:
/// WinAppRuntime.Singleton republica su rama 8000 después de la 8002 (por fecha
/// ganaba la 8000.994, más antigua que la instalada), y Xbox Identity Provider
/// conserva bundles de 2018 numerados 2017.523.613.x junto al 12.130 actual
/// (por versión ganaba el de 2018: Windows lo omitía por tener ya uno superior
/// y la actualización volvía a aparecer en cada comprobación).
///
/// Sin rango, la marca de publicación: viene en ISO-8601 y con el mismo
/// formato, así que el orden alfabético es el cronológico y comparar el texto
/// evita traer un analizador de fechas.
fn is_newer(candidate: &UwpCandidate, existing: &UwpCandidate) -> bool {
    if let (Some(candidate), Some(existing)) = (candidate.rank, existing.rank) {
        if candidate != existing {
            return candidate > existing;
        }
    }
    match (candidate.modified.as_deref(), existing.modified.as_deref()) {
        (Some(candidate), Some(existing)) if candidate != existing => candidate > existing,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        // El mismo archivo republicado: la marca no cambia porque el archivo no
        // ha cambiado, pero sí la revisión, y sólo la alta sigue teniendo
        // archivos publicados. Sin este desempate ganaba la que primero saliera
        // del mapa —un orden que cambia en cada consulta—, y de vez en cuando
        // tocaba pedir el enlace de una identidad que ya no tenía ninguno.
        _ => revision_of(candidate) > revision_of(existing),
    }
}

/// El número de revisión de una publicación, o cero si no lo dice.
fn revision_of(candidate: &UwpCandidate) -> u64 {
    candidate
        .package
        .revision_number
        .as_deref()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

async fn uwp_packages(product_id: &str, ring: &str) -> Result<Vec<StorePackage>, String> {
    let category = category_of(product_id).await?;

    for attempt in 0..2 {
        let body = crate::msstore_soap::SYNC_UPDATES
            .replace("{1}", &cookie().await?)
            .replace("{2}", &category)
            .replace("{3}", ring);
        let response = post_soap(
            fe3_url(false),
            body,
            "consultar los paquetes del producto",
        )
        .await?;
        let packages = parse_package_list(&response, product_id)?;
        if !packages.is_empty() {
            return Ok(packages);
        }
        // Una sesión caducada se contesta con una lista vacía, no con un error.
        if attempt == 0 {
            *COOKIE.lock() = None;
        }
    }

    Err(format!(
        "El servicio de entrega no publicó paquetes de {product_id} en el canal {}.",
        ring_label(ring)
    ))
}

fn win32_packages_from_details(product_id: &str, details: &Value) -> Vec<StorePackage> {
    let Some(architectures) = details
        .get("installer")
        .and_then(|installer| installer.get("architectures"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };

    architectures
        .iter()
        .filter_map(|(arch, entry)| {
            let url = text_field(entry, "sourceUri").or_else(|| text_field(entry, "cdnUri"))?;
            let file_name = url.rsplit('/').next().unwrap_or("installer.exe").to_string();
            let file_type = file_name
                .rsplit_once('.')
                .map(|(_, extension)| extension.to_lowercase())
                .unwrap_or_else(|| "exe".into());
            let hash = text_field(entry, "hash").map(|value| value.to_lowercase());
            Some(StorePackage {
                product_id: product_id.to_string(),
                kind: ProductKind::Win32.as_str(),
                is_dependency: false,
                uri: url,
                arch: arch.to_lowercase(),
                file_name,
                file_type,
                size: 0,
                digest_algorithm: hash.as_ref().map(|_| "SHA256".to_string()),
                digest: hash,
                // Un instalador clásico trae su enlace directo: no hay nada
                // que correlacionar.
                file_digest: None,
                update_id: None,
                revision_number: None,
                silent_args: text_field(entry, "args").map(|args| args.replace('"', "")),
            })
        })
        .collect()
}

async fn win32_packages_from_manifest(product_id: &str) -> Result<Vec<StorePackage>, String> {
    let manifest = get_json(
        &manifest_url(product_id),
        "consultar el manifiesto del producto",
    )
    .await?;

    let versions = manifest
        .get("Data")
        .and_then(|data| data.get("Versions"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut packages = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for version in versions {
        let installers = version
            .get("Installers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for installer in installers {
            let Some(url) = text_field(&installer, "InstallerUrl") else {
                continue;
            };
            if !seen.insert(url.clone()) {
                continue;
            }
            let file_type = text_field(&installer, "InstallerType")
                .unwrap_or_else(|| {
                    url.rsplit_once('.')
                        .map(|(_, extension)| extension.to_string())
                        .unwrap_or_else(|| "exe".into())
                })
                .to_lowercase();
            if !matches!(file_type.as_str(), "exe" | "msi") {
                continue;
            }
            let url_file_name = url.rsplit('/').next().unwrap_or("installer").to_string();
            let file_name = match text_field(&installer, "InstallerLocale") {
                Some(locale) => format!("{locale}-{url_file_name}"),
                None => url_file_name,
            };
            let hash = text_field(&installer, "InstallerSha256").map(|value| value.to_lowercase());
            packages.push(StorePackage {
                product_id: product_id.to_string(),
                kind: ProductKind::Win32.as_str(),
                is_dependency: false,
                arch: text_field(&installer, "Architecture")
                    .map(|value| value.to_lowercase())
                    .unwrap_or_else(|| architecture_in(&url).to_string()),
                file_name,
                file_type,
                size: 0,
                digest_algorithm: hash.as_ref().map(|_| "SHA256".to_string()),
                digest: hash,
                // Un instalador clásico trae su enlace directo: no hay nada
                // que correlacionar.
                file_digest: None,
                update_id: None,
                revision_number: None,
                silent_args: installer
                    .get("InstallerSwitches")
                    .and_then(|switches| switches.get("Silent"))
                    .and_then(Value::as_str)
                    .map(|args| args.replace('"', "")),
                uri: url,
            });
        }
    }
    Ok(packages)
}

/// Los paquetes que hay que descargar para instalar un producto en este equipo.
pub async fn packages(
    product_id: &str,
    ring: &str,
    arch: &str,
) -> Result<Vec<StorePackage>, String> {
    let product_id = normalize_product_id(product_id)?;
    let ring = normalize_ring(ring);
    let kind = ProductKind::from_product_id(&product_id)
        .ok_or("Producto de la Microsoft Store no reconocido.")?;

    let key = packages_key(&product_id, ring);
    let all = match cached_packages(&key) {
        Some(cached) => cached,
        None => {
            let resolved = match kind {
                ProductKind::Uwp => uwp_packages(&product_id, ring).await?,
                ProductKind::Win32 => {
                    let from_details = details(&product_id)
                        .await
                        .map(|details| win32_packages_from_details(&product_id, &details))
                        .unwrap_or_default();
                    if from_details.is_empty() {
                        win32_packages_from_manifest(&product_id).await?
                    } else {
                        from_details
                    }
                }
            };
            remember_packages(&key, &resolved);
            resolved
        }
    };

    let mut filtered = filter_by_arch(all, arch);
    // Pedir «todas» las arquitecturas es pedirlas a propósito; en cualquier
    // otro caso un instalador clásico se queda en uno.
    if kind == ProductKind::Win32 && !arch.trim().eq_ignore_ascii_case("all") {
        filtered = best_win32(filtered, &resolve_arch(arch));
    }
    if filtered.is_empty() {
        return Err(format!(
            "No hay paquetes de {product_id} para {} en el canal {}.",
            resolve_arch(arch),
            ring_label(ring)
        ));
    }
    Ok(filtered)
}

/// Canjea la identidad de un paquete UWP por su dirección de descarga.
///
/// La dirección va firmada y caduca en minutos, así que se pide justo antes de
/// usarla y no se guarda en ninguna parte.
pub async fn download_url(package: &StorePackage, ring: &str) -> Result<String, String> {
    if !package.uri.trim().is_empty() {
        return Ok(package.uri.clone());
    }
    let (Some(update_id), Some(revision)) =
        (package.update_id.as_deref(), package.revision_number.as_deref())
    else {
        return Err(format!(
            "El paquete {} no indica de dónde descargarse.",
            package.file_name
        ));
    };

    let response = file_locations(update_id, revision, ring).await?;
    // `FileDigest` no es la huella preferida para comprobar el contenido. Es
    // el SHA-1 histórico con el que el servicio identifica cuál de los enlaces
    // devueltos pertenece a este paquete. Usar aquí el SHA-256 hace que no case
    // ninguno y puede acabar descargando otro archivo de la misma respuesta.
    let link = parse_download_url(&response, package.file_digest.as_deref());
    if link.is_err() {
        // Qué llegó de verdad: sin esto, la próxima vez que ocurra sólo consta
        // la huella que se pedía y no hay con qué compararla.
        let published = digests_in(&response);
        crate::logger::debug(
            "msstore",
            format!(
                "El servicio devolvió para {} las huellas [{}]",
                package.file_name,
                published.join(", ")
            ),
        );
        // Una identidad caducada se contesta con los archivos de otra; sin
        // ningún archivo, lo que pasa es que el de esta todavía no existe.
        if published.is_empty() {
            return Err(unavailable_package(package));
        }
    }
    link
}

/// Por qué no se puede descargar un paquete que el canal anuncia.
///
/// Pasa mientras Microsoft publica una versión: unas consultas al servicio de
/// entrega ya la listan y otras no, y el enlace de su archivo aún no existe.
/// WinAppRuntime.Singleton 8002.6.4.0 llegó a ofrecerse como actualización así,
/// y el aviso era una huella en base64 que no explicaba nada.
fn unavailable_package(package: &StorePackage) -> String {
    let name = package
        .file_name
        .split('_')
        .next()
        .unwrap_or(&package.file_name);
    let what = match version_in_moniker(&package.file_name) {
        Some(version) => format!("la versión {version} de {name}"),
        None => name.to_string(),
    };
    format!(
        "Microsoft anuncia {what}, pero su servicio de entrega todavía no ofrece el archivo. \
         Suele pasar mientras la está publicando: no se ha cambiado nada; vuelve a intentarlo más tarde."
    )
}

/// La respuesta del servicio de entrega con los archivos de una identidad.
async fn file_locations(update_id: &str, revision: &str, ring: &str) -> Result<String, String> {
    let body = crate::msstore_soap::DOWNLOAD_URL
        .replace("{1}", update_id)
        .replace("{2}", revision)
        .replace("{3}", normalize_ring(ring));
    post_soap(
        fe3_url(true),
        body,
        "obtener el enlace de descarga del paquete",
    )
    .await
}

/// Si el servicio de entrega ofrece ya algún archivo de un paquete.
///
/// Ante la duda —sin identidad que preguntar o sin respuesta— se da por
/// ofrecido: callar una actualización real es peor que anunciar una que luego
/// diga por qué no se pudo descargar.
async fn file_offered(package: &StorePackage, ring: &str) -> bool {
    if !package.uri.trim().is_empty() {
        return true;
    }
    let (Some(update_id), Some(revision)) =
        (package.update_id.as_deref(), package.revision_number.as_deref())
    else {
        return true;
    };
    match file_locations(update_id, revision, ring).await {
        Ok(response) => !digests_in(&response).is_empty(),
        Err(_) => true,
    }
}

/// Las huellas que el servicio sí publicó en una respuesta.
fn digests_in(xml_text: &str) -> Vec<String> {
    let Ok(document) = xml::parse(xml_text) else {
        return Vec::new();
    };
    let mut locations = Vec::new();
    document.find_all("FileLocation", &mut locations);
    locations
        .iter()
        .filter_map(|location| location.text_of("FileDigest"))
        .collect()
}

/// La dirección de descarga dentro de la respuesta.
///
/// Cuando la respuesta trae varias, la que corresponde es la del archivo cuya
/// huella coincide con la del paquete que se está descargando.
pub fn parse_download_url(xml_text: &str, file_digest: Option<&str>) -> Result<String, String> {
    let document = xml::parse(xml_text)?;

    if let Some(file_digest) = file_digest
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let mut locations = Vec::new();
        document.find_all("FileLocation", &mut locations);
        for location in locations {
            if location
                .text_of("FileDigest")
                .is_some_and(|value| value == file_digest)
            {
                if let Some(url) = location.text_of("Url") {
                    return Ok(url);
                }
            }
        }
        // Con una identidad concreta no es seguro escoger el primer enlace:
        // una sola respuesta puede contener archivos distintos. Fallar aquí
        // evita descargar cientos de megas para descubrir al final que la
        // huella de ese otro archivo, correctamente, no coincide.
        return Err(format!(
            "El servicio de entrega no devolvió el enlace del archivo con huella {file_digest}."
        ));
    }

    document
        .find("Url")
        .map(|node| node.inner_text().trim().to_string())
        .filter(|url| !url.is_empty())
        .ok_or_else(|| "El servicio de entrega no devolvió un enlace de descarga.".into())
}

/// Vuelve a preguntar por los paquetes del producto sin usar lo recordado.
///
/// Devuelve el que ocupa el sitio de este —el del mismo nombre completo—, que
/// es el único que cabe en la ruta que la descarga ya tiene reservada, o
/// `Ok(None)` si el canal ya no lo publica. `Err` si no se pudo preguntar.
async fn refreshed_package(
    package: &StorePackage,
    ring: &str,
) -> Result<Option<StorePackage>, String> {
    if ProductKind::from_product_id(&package.product_id) != Some(ProductKind::Uwp) {
        return Err(format!("{} no es un paquete UWP", package.file_name));
    }
    let ring = normalize_ring(ring);
    let key = packages_key(&package.product_id, ring);
    PACKAGES_CACHE
        .lock()
        .get_or_insert_with(HashMap::new)
        .remove(&key);
    let resolved = uwp_packages(&package.product_id, ring).await?;
    remember_packages(&key, &resolved);
    Ok(resolved
        .into_iter()
        .find(|candidate| candidate.file_name == package.file_name))
}

/// El enlace de descarga de un paquete, rehaciendo su identidad si la que se
/// guardaba ya no vale.
///
/// La lista de paquetes se recuerda cinco minutos y la comprobación de
/// actualizaciones la deja escrita antes de que nadie pulse nada. En ese hueco
/// Microsoft puede republicar el producto, y entonces la identidad guardada se
/// queda sin archivos publicados: el servicio contesta, pero con los de otra, y
/// entre ellos no está la huella que se pide. Volver a listar y reintentar una
/// vez es lo que hasta ahora había que hacer a mano, cerrando el aviso y
/// pulsando otra vez.
///
/// Devuelve también el paquete con el que se consiguió el enlace cuando no es
/// el de partida: su huella, y no la caducada, es la que hay que comprobar
/// sobre lo descargado.
async fn download_link(
    package: &StorePackage,
    ring: &str,
) -> Result<(String, Option<StorePackage>), String> {
    let stale = match download_url(package, ring).await {
        Ok(url) => return Ok((url, None)),
        Err(error) => error,
    };
    let fresh = match refreshed_package(package, ring).await {
        Ok(Some(fresh)) => fresh,
        // La versión anunciada ya ni figura: estaba a medio publicar o se ha
        // retirado. Ninguna de las dos se arregla reintentando ahora.
        Ok(None) => return Err(unavailable_package(package)),
        Err(_) => return Err(stale),
    };
    // Si el reintento también falla, lo que se cuenta es el primer error: el
    // segundo describe una identidad que el usuario nunca llegó a pedir.
    let url = download_url(&fresh, ring).await.map_err(|_| stale)?;
    crate::logger::warn(
        "msstore",
        format!(
            "La identidad guardada de {} ya no tenía archivos publicados; se reintentó con la que publica ahora el canal {}.",
            package.file_name,
            ring_label(normalize_ring(ring))
        ),
    );
    Ok((url, Some(fresh)))
}

// ---------------------------------------------------------------------------
// Descarga e instalación
// ---------------------------------------------------------------------------

/// Dónde se guardan los paquetes de un producto mientras se instalan.
///
/// Cuelga de la carpeta de descargas de la tienda, que se vacía en cada
/// arranque: un paquete a medio bajar no sobrevive a la sesión.
pub fn download_dir(product_id: &str, ring: &str) -> PathBuf {
    crate::paths::package_download_dir(&task_id(product_id)).join(normalize_ring(ring))
}

/// La ruta que le corresponde a un paquete dentro de esa carpeta.
pub fn package_path(directory: &Path, package: &StorePackage) -> PathBuf {
    if package.is_dependency {
        directory.join("Dependencies").join(package.stored_name())
    } else {
        directory.join(package.stored_name())
    }
}

/// Descarga un paquete, reutilizando el que ya estuviera en disco cuando se
/// puede demostrar que es el mismo.
pub async fn fetch_package(
    package: &StorePackage,
    ring: &str,
    destination: &Path,
    flags: &DownloadFlags,
    on_progress: impl FnMut(u32, String, bool),
) -> Result<(), String> {
    if destination.exists() {
        let reusable = if package.has_digest() {
            verify_digest(
                destination,
                package.digest.as_deref().unwrap_or_default(),
                package.digest_algorithm.as_deref().unwrap_or_default(),
            )
            .unwrap_or(false)
        } else {
            package.size > 0
                && std::fs::metadata(destination)
                    .map(|meta| meta.len() == package.size)
                    .unwrap_or(false)
        };
        if reusable {
            crate::logger::info(
                "msstore",
                format!("Se reutiliza el paquete ya descargado {}", package.file_name),
            );
            return Ok(());
        }
        let _ = std::fs::remove_file(destination);
    }

    let (url, refreshed) = download_link(package, ring).await?;
    // A partir de aquí manda el paquete que dio el enlace: comprobar lo
    // descargado contra la huella de la identidad caducada lo tiraría entero.
    let package = refreshed.as_ref().unwrap_or(package);
    download::download_url(&url, destination, flags, on_progress).await?;

    if package.has_digest() {
        let verified = verify_digest(
            destination,
            package.digest.as_deref().unwrap_or_default(),
            package.digest_algorithm.as_deref().unwrap_or_default(),
        )?;
        if !verified {
            let _ = std::fs::remove_file(destination);
            return Err(format!(
                "El paquete {} no coincide con la huella publicada por Microsoft y se ha descartado.",
                package.file_name
            ));
        }
    } else {
        crate::logger::warn(
            "msstore",
            format!(
                "Microsoft no publicó huella para {}; se instala sin comprobarla.",
                package.file_name
            ),
        );
    }
    Ok(())
}

/// Instala un componente del sistema mediante el agente oficial de Microsoft
/// Store y comprueba después que AppX alcanzó realmente la versión solicitada.
pub fn install_official_store_product(
    product_id: &str,
    packages: &[StorePackage],
) -> Result<usize, String> {
    let args = official_store_install_args(product_id);
    let arg_refs = args.iter().map(String::as_str).collect::<Vec<_>>();
    crate::logger::info(
        "msstore",
        format!(
            "Instalando el componente {product_id} mediante la fuente oficial msstore de WinGet."
        ),
    );

    let execution = crate::process::hidden_winget_output(&arg_refs)
        .map_err(|error| format!("No se pudo iniciar Windows Package Manager: {error}"));
    let winget_error = match execution {
        Ok(output) if output.success() => None,
        Ok(output) => Some(format_winget_failure(&output)),
        Err(error) => Some(error),
    };

    match verify_requested_main_packages(packages) {
        Ok(installed) => {
            if let Some(error) = winget_error {
                crate::logger::warn(
                    "msstore",
                    format!(
                        "WinGet informó un error para {product_id}, pero Windows confirma la versión solicitada con estado Ok: {error}"
                    ),
                );
            }
            Ok(installed)
        }
        Err(verification_error) => Err(match winget_error {
            Some(error) => format!("{error}\n{verification_error}"),
            None => verification_error,
        }),
    }
}

fn official_store_install_args(product_id: &str) -> Vec<String> {
    vec![
        "install".into(),
        "--id".into(),
        product_id.trim().to_ascii_uppercase(),
        "--source".into(),
        "msstore".into(),
        "--exact".into(),
        "--silent".into(),
        "--accept-package-agreements".into(),
        "--accept-source-agreements".into(),
        "--disable-interactivity".into(),
        "--force".into(),
    ]
}

fn format_winget_failure(output: &crate::process::CapturedOutput) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    let code = output
        .code
        .map(|value| value.to_string())
        .unwrap_or_else(|| "desconocido".into());
    if detail.is_empty() {
        format!("Windows Package Manager terminó con el código {code}.")
    } else {
        format!("Windows Package Manager terminó con el código {code}: {detail}")
    }
}

fn verify_requested_main_packages(packages: &[StorePackage]) -> Result<usize, String> {
    let targets = packages
        .iter()
        .filter(|package| !package.is_dependency)
        .collect::<Vec<_>>();
    if targets.is_empty() {
        return Err("Microsoft no devolvió un paquete principal que se pueda comprobar.".into());
    }

    let mut missing = Vec::new();
    for package in &targets {
        if installed_target_version(package).is_none() {
            missing.push(package.file_name.clone());
        }
    }
    if missing.is_empty() {
        Ok(targets.len())
    } else {
        Err(format!(
            "Windows no registró todavía la versión solicitada con estado Ok: {}.",
            missing.join(", ")
        ))
    }
}

/// Instala un paquete ya descargado.
///
/// Un paquete empaquetado lo registra Windows; un instalador clásico se ejecuta
/// con los modificadores silenciosos que publica su manifiesto, y sin ellos se
/// deja que enseñe su asistente, que es lo único que puede hacer.
pub fn install_package(package: &StorePackage, path: &Path) -> Result<(), String> {
    match ProductKind::from_product_id(&package.product_id) {
        Some(ProductKind::Uwp) => install_appx(package, path),
        _ => install_win32(package, path),
    }
}

/// Esperas antes de repetir un registro que chocó con otro despliegue.
const APPX_CONFLICT_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_secs(3), Duration::from_secs(8)];

fn install_appx(package: &StorePackage, path: &Path) -> Result<(), String> {
    let escaped = path.to_string_lossy().replace('\'', "''");
    let script = format!(
        "$ErrorActionPreference='Stop'; try {{ Add-AppxPackage -Path '{escaped}' \
-ForceApplicationShutdown }} catch {{ $bytes=[Text.Encoding]::UTF8.GetBytes($_.Exception.Message); \
$encoded=[Convert]::ToBase64String($bytes); \
[Console]::Error.WriteLine('WINSLIM_UTF8:'+$encoded); exit 1 }}"
    );
    let mut retries = APPX_CONFLICT_RETRY_DELAYS.iter();
    let detail = loop {
        let output = crate::process::hidden_output(
            "powershell.exe",
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                script.as_str(),
            ],
        )
        .map_err(|error| format!("Windows no pudo registrar el paquete: {error}"))?;

        if output.success() {
            return Ok(());
        }
        let detail = decode_powershell_error(&output.stderr);
        // Las instalaciones de esta aplicación ya no se solapan, pero Windows
        // puede estar desplegando el mismo framework por su cuenta: en una ISO
        // recién instalada la Microsoft Store se actualiza sola en cuanto
        // arranca. Ese choque se resuelve repitiendo cuando el otro termina.
        match retries.next() {
            Some(delay) if is_transient_deployment_conflict(&detail) => {
                crate::logger::warn(
                    "msstore",
                    format!(
                        "Windows rechazó {} por un despliegue simultáneo; se reintentará en {} s. Error: {detail}",
                        path.display(),
                        delay.as_secs(),
                    ),
                );
                std::thread::sleep(*delay);
            }
            _ => break detail,
        }
    };
    if is_newer_appx_already_installed(&detail) {
        crate::logger::info(
            "msstore",
            format!(
                "Se omite {} porque Windows ya tiene instalada una versión superior.",
                path.display()
            ),
        );
        return Ok(());
    }
    // AppX puede terminar el registro del paquete principal y fallar después
    // en una tarea auxiliar del despliegue. En ese caso PowerShell devuelve
    // 0x80073CF9/0x80004005 aunque Get-AppxPackage ya muestra exactamente la
    // versión solicitada con estado Ok. El resultado real de Windows manda:
    // sólo convertimos el error en éxito cuando podemos demostrarlo.
    if let Some(installed_version) = installed_target_version(package) {
        crate::logger::warn(
            "msstore",
            format!(
                "Windows informó un error al terminar {}, pero la versión {} ya está registrada con estado Ok; se da la instalación por completada. Error original: {}",
                path.display(),
                installed_version,
                detail.lines().next().unwrap_or(&detail)
            ),
        );
        return Ok(());
    }
    Err(if detail.is_empty() {
        format!(
            "Windows rechazó el paquete {} sin dar explicaciones.",
            path.display()
        )
    } else {
        format!("Windows rechazó el paquete: {detail}")
    })
}

/// `Add-AppxPackage` devuelve 0x80073D06 cuando el paquete solicitado ya está
/// cubierto por una versión más reciente. Esto es habitual en dependencias de
/// Microsoft Store y no debe impedir que se instale el paquete principal.
fn is_newer_appx_already_installed(detail: &str) -> bool {
    detail.to_ascii_lowercase().contains("0x80073d06")
}

/// Errores con los que AppX responde cuando otro despliegue está tocando el
/// mismo paquete en ese momento. Suelen llegar envueltos en 0x80073CF9, que
/// por sí solo no dice nada, así que se busca el código interno:
/// 0x80070490 (ERROR_NOT_FOUND), 0x80070020 (ERROR_SHARING_VIOLATION) y
/// 0x80073D02 (recursos del paquete en uso).
fn is_transient_deployment_conflict(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    ["0x80070490", "0x80070020", "0x80073d02"]
        .iter()
        .any(|code| detail.contains(code))
}

/// Confirma el resultado de un paquete principal después de que AppX haya
/// devuelto un error. Los frameworks no se aceptan por esta vía: una aplicación
/// sólo puede darse por instalada cuando su propio paquete alcanzó la versión
/// pedida y Windows lo considera sano.
fn installed_target_version(package: &StorePackage) -> Option<String> {
    if package.is_dependency {
        return None;
    }
    let name = package.file_name.split('_').next()?.trim();
    let family = family_in_moniker(&package.file_name)?;
    let requested = version_in_moniker(&package.file_name)?;
    let bundle = is_bundle(package);
    if name.is_empty() {
        return None;
    }

    // El registro puede asentarse justo después de que termine el proceso que
    // devolvió el error. Los reintentos sólo ocurren en ese camino excepcional.
    for attempt in 0..3 {
        if let Some(installed) = registered_package_version(name, &family, bundle) {
            if version_reaches(&installed, &requested) {
                return Some(installed);
            }
        }
        if attempt < 2 {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    None
}

fn version_reaches(installed: &str, requested: &str) -> bool {
    installed.trim().eq_ignore_ascii_case(requested.trim())
        || crate::detect::is_newer(installed, requested) == Some(true)
}

#[cfg(windows)]
fn registered_package_version(name: &str, family: &str, bundle: bool) -> Option<String> {
    let escaped = name.replace('\'', "''");
    let escaped_family = family.replace('\'', "''");
    let package_type = if bundle {
        " -PackageTypeFilter Bundle"
    } else {
        ""
    };
    let script = format!(
        "$package=Get-AppxPackage -Name '{escaped}'{package_type} | Where-Object {{ $_.PackageFamilyName -eq '{escaped_family}' -and $_.Status.ToString() -eq 'Ok' }} | Sort-Object Version -Descending | Select-Object -First 1; \
if ($null -ne $package) {{ $package.Version.ToString() }}"
    );
    let output = crate::process::hidden_output(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script.as_str(),
        ],
    )
    .ok()?;
    if !output.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!version.is_empty()).then_some(version)
}

#[cfg(not(windows))]
fn registered_package_version(_name: &str, _family: &str, _bundle: bool) -> Option<String> {
    None
}

/// PowerShell 5 escribe su consola redirigida con la página de códigos del
/// sistema, no necesariamente UTF-8. Para no convertir `versión` en `versi�n`,
/// el pequeño script de arriba envía el mensaje UTF-8 en Base64 y aquí se
/// recupera. La salida sin prefijo se conserva como alternativa para errores
/// producidos antes de entrar en el bloque `catch`.
fn decode_powershell_error(stderr: &[u8]) -> String {
    use base64::Engine;

    let raw = String::from_utf8_lossy(stderr).trim().to_string();
    let Some(encoded) = raw
        .lines()
        .find_map(|line| line.trim().strip_prefix("WINSLIM_UTF8:"))
    else {
        return raw;
    };
    base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or(raw)
}

fn install_win32(package: &StorePackage, path: &Path) -> Result<(), String> {
    let arguments: Vec<String> = package
        .silent_args
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();

    let is_msi = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("msi"));

    let (program, arguments) = if is_msi {
        let mut parts = vec!["/i".to_string(), path.to_string_lossy().to_string()];
        if arguments.is_empty() {
            parts.push("/qn".into());
        } else {
            parts.extend(arguments);
        }
        ("msiexec.exe".to_string(), parts)
    } else {
        (path.to_string_lossy().to_string(), arguments)
    };

    let mut command = std::process::Command::new(&program);
    // Un instalador que no sabe ir callado necesita enseñar su asistente; el
    // resto no tiene por qué abrir una consola.
    if is_msi || !arguments.is_empty() {
        crate::process::background(&mut command);
    }
    command.args(&arguments);
    if let Some(parent) = path.parent() {
        command.current_dir(parent);
    }

    let status = command
        .status()
        .map_err(|error| format!("No se pudo ejecutar el instalador: {error}"))?;
    match status.code() {
        Some(0) => Ok(()),
        // 1641 y 3010 son instalaciones correctas que piden reiniciar.
        Some(1641) | Some(3010) => Ok(()),
        Some(1602) => Err("La instalación fue cancelada.".into()),
        Some(code) => Err(format!("El instalador terminó con el código {code}.")),
        None => Err("El instalador se cerró antes de terminar.".into()),
    }
}

// ---------------------------------------------------------------------------
// Lo que el equipo ya tiene puesto
// ---------------------------------------------------------------------------

/// Una aplicación de la tienda que Windows tiene registrada para este usuario.
///
/// Se pregunta por `SignatureKind` porque es lo único que distingue de verdad
/// lo que salió de la tienda: por el nombre del paquete no se sabe, y media
/// docena de componentes del propio Windows viven en el mismo sitio y con la
/// misma forma. Los frameworks y los paquetes de recursos se quedan fuera: son
/// piezas de otras aplicaciones, no aplicaciones.
#[derive(Debug, Clone, Serialize)]
pub struct InstalledApp {
    /// `Microsoft.WindowsCalculator_8wekyb3d8bbwe`
    pub family: String,
    /// `Microsoft.WindowsCalculator_11.2210.0.0_x64__8wekyb3d8bbwe`
    pub full_name: String,
    /// `Microsoft.WindowsCalculator`
    pub name: String,
    /// El nombre con el que la llama el menú Inicio, cuando lo publica.
    pub display_name: String,
    pub version: String,
    /// Versión de la identidad externa cuando la aplicación llegó dentro de
    /// un bundle. No se enseña: sirve para comparar bundle con bundle en vez
    /// de enfrentarla por error a la versión del paquete interno.
    #[serde(skip_serializing)]
    bundle_version: Option<String>,
    pub install_location: String,
    /// Windows se reserva algunos paquetes suyos y no deja quitarlos.
    pub can_uninstall: bool,
    /// `shell:AppsFolder\Familia!Aplicación`, cuando hay algo que abrir.
    pub launch_target: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AppxPackageRow {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "PackageFamilyName", default)]
    family: String,
    #[serde(rename = "PackageFullName", default)]
    full_name: String,
    #[serde(rename = "Version", default)]
    version: String,
    #[serde(rename = "IsBundle", default)]
    is_bundle: bool,
    #[serde(rename = "InstallLocation", default)]
    install_location: String,
    #[serde(rename = "NonRemovable", default)]
    non_removable: bool,
}

const INSTALLED_TTL: Duration = Duration::from_secs(30);
type InstalledSnapshot = Arc<OnceLock<(Instant, Vec<InstalledApp>)>>;
static INSTALLED_CACHE: Mutex<Option<InstalledSnapshot>> = Mutex::new(None);

/// Olvida lo que se sabía del equipo, porque acaba de cambiar.
pub fn forget_installed() {
    *INSTALLED_CACHE.lock() = None;
}

/// Las aplicaciones de la tienda instaladas en este equipo.
///
/// No sale a la red: es una consulta a Windows y un cruce con el menú Inicio,
/// las dos cosas ya cacheadas, así que se puede pedir cada vez que se dibuja
/// una lista.
pub fn installed_apps() -> Vec<InstalledApp> {
    cached_installed_apps(&INSTALLED_CACHE, scan_installed_apps)
}

fn cached_installed_apps(
    cache: &Mutex<Option<InstalledSnapshot>>,
    scan: impl Fn() -> Vec<InstalledApp>,
) -> Vec<InstalledApp> {
    loop {
        // Varias búsquedas simultáneas comparten un solo PowerShell. Soltar el
        // cerrojo antes de esperar permite invalidar la lectura al instalar.
        let snapshot = {
            let mut slot = cache.lock();
            if let Some((stored, _)) = slot.as_ref().and_then(|current| current.get()) {
                if stored.elapsed() >= INSTALLED_TTL {
                    *slot = None;
                }
            }
            slot.get_or_insert_with(Default::default).clone()
        };
        let (_, apps) = snapshot.get_or_init(|| {
            let apps = scan();
            (Instant::now(), apps)
        });
        // Si cambió el equipo durante la consulta, recoger la nueva lectura:
        // la anterior no puede volver a publicar lo que se acaba de quitar.
        if cache
            .lock()
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &snapshot))
        {
            return apps.clone();
        }
    }
}

/// El nombre visible de cada familia, según el menú Inicio, y con qué abrirla.
fn start_menu_names() -> HashMap<String, (String, String)> {
    let mut names = HashMap::new();
    for app in crate::detect::scan_start_apps() {
        let Some(family) = crate::msix::family_from_identifier(&app.app_id) else {
            continue;
        };
        names
            .entry(family)
            .or_insert_with(|| (app.name.clone(), format!("shell:AppsFolder\\{}", app.app_id)));
    }
    names
}

#[cfg(windows)]
fn scan_installed_apps() -> Vec<InstalledApp> {
    const SCAN_TIMEOUT: Duration = Duration::from_secs(45);
    // Los nombres del menú Inicio salen de otro PowerShell que no depende de
    // éste. Pedidos a la vez cuestan lo que el más lento, no la suma de los dos,
    // y el arranque los esperaba uno detrás de otro.
    let names_task = std::thread::spawn(start_menu_names);
    // `Version` es un objeto de .NET: sin convertirlo a texto, `ConvertTo-Json`
    // devuelve sus cuatro números por separado y aquí llegaría vacío.
    let script = "Get-AppxPackage -PackageTypeFilter Main,Bundle | Where-Object { $_.SignatureKind -eq 'Store' -and \
-not $_.IsFramework -and -not $_.IsResourcePackage } | Select-Object Name,PackageFamilyName,\
PackageFullName,@{n='Version';e={$_.Version.ToString()}},IsBundle,InstallLocation,NonRemovable | \
ConvertTo-Json -Compress";
    let output = match crate::process::hidden_output_timeout(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ],
        SCAN_TIMEOUT,
    ) {
        Ok(output) if output.success() => output,
        Ok(output) => {
            crate::logger::warn(
                "msstore",
                format!(
                    "Get-AppxPackage terminó con código {:?}: {}",
                    output.code,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            );
            return Vec::new();
        }
        Err(error) => {
            crate::logger::warn(
                "msstore",
                format!("No se pudo consultar los paquetes instalados: {error}"),
            );
            return Vec::new();
        }
    };

    let text = String::from_utf8_lossy(&output.stdout);
    let Ok(value) = serde_json::from_str::<Value>(text.trim()) else {
        return Vec::new();
    };
    // Con un solo paquete instalado PowerShell devuelve el objeto suelto.
    let rows = match value {
        Value::Array(items) => items,
        other => vec![other],
    };
    let names = names_task.join().unwrap_or_default();

    let rows = rows
        .into_iter()
        .filter_map(|row| serde_json::from_value::<AppxPackageRow>(row).ok())
        .filter(|row| !row.family.trim().is_empty())
        .collect::<Vec<_>>();
    let mut bundle_versions = HashMap::<String, String>::new();
    for row in rows.iter().filter(|row| row.is_bundle) {
        let key = row.family.to_ascii_lowercase();
        let replace = bundle_versions
            .get(&key)
            .and_then(|current| crate::detect::is_newer(&row.version, current))
            .unwrap_or(true);
        if replace {
            bundle_versions.insert(key, row.version.clone());
        }
    }

    let apps: Vec<InstalledApp> = rows
        .into_iter()
        .filter(|row| !row.is_bundle)
        .map(|row| {
            let start_menu = names.get(&row.family);
            let bundle_version = bundle_versions
                .get(&row.family.to_ascii_lowercase())
                .cloned();
            InstalledApp {
                display_name: start_menu
                    .map(|(name, _)| name.clone())
                    .unwrap_or_else(|| friendly_name(&row.name)),
                launch_target: start_menu.map(|(_, target)| target.clone()),
                family: row.family,
                full_name: row.full_name,
                name: row.name,
                version: row.version,
                bundle_version,
                install_location: row.install_location,
                can_uninstall: !row.non_removable,
            }
        })
        .collect();

    crate::logger::debug(
        "msstore",
        format!("Aplicaciones de la tienda instaladas: {}", apps.len()),
    );
    apps
}

#[cfg(not(windows))]
fn scan_installed_apps() -> Vec<InstalledApp> {
    Vec::new()
}

/// Un nombre presentable a partir del identidad del paquete, para cuando el
/// menú Inicio no publica ninguno: `Microsoft.WindowsCalculator` no es un
/// nombre, pero `WindowsCalculator` al menos se lee.
fn friendly_name(identity: &str) -> String {
    identity
        .rsplit('.')
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(identity)
        .to_string()
}

pub fn installed_by_family(family: &str) -> Option<InstalledApp> {
    installed_apps()
        .into_iter()
        .find(|app| app.family.eq_ignore_ascii_case(family))
}

/// Quita una aplicación de la tienda.
///
/// Windows aplaza la retirada de un paquete que esté en uso igual que aplaza
/// una actualización, así que se cierra antes lo que corra dentro de él; si no,
/// la orden dice que fue bien y la aplicación sigue ahí.
pub fn uninstall(family: &str) -> Result<String, String> {
    let app = installed_by_family(family)
        .ok_or_else(|| format!("Windows ya no tiene registrada la aplicación {family}."))?;
    if !app.can_uninstall {
        return Err(format!(
            "Windows no permite quitar '{}': es un componente del sistema.",
            app.display_name
        ));
    }

    let folder = std::path::PathBuf::from(&app.install_location);
    if crate::msix::is_package_folder(&folder) {
        crate::process::close_application_at(&folder, Duration::from_secs(5));
    }

    let escaped = app.full_name.replace('\'', "''");
    let script = format!(
        "$ErrorActionPreference='Stop'; try {{ Remove-AppxPackage -Package '{escaped}' }} \
catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}"
    );
    let output = crate::process::hidden_output(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script.as_str(),
        ],
    )
    .map_err(|error| format!("Windows no pudo quitar el paquete: {error}"))?;

    forget_installed();
    crate::detect::clear_detection_caches();

    if !output.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() {
            format!(
                "Windows no pudo quitar '{}' y no dio explicaciones.",
                app.display_name
            )
        } else {
            format!("Windows no pudo quitar '{}': {detail}", app.display_name)
        });
    }

    // La orden puede terminar bien y dejar la retirada pendiente de que se
    // cierre lo último que quede abierto del paquete.
    if crate::msix::is_registered(&app.family) {
        return Ok(format!(
            "{} se quitará en cuanto se cierre del todo; Windows la mantiene registrada hasta entonces.",
            app.display_name
        ));
    }
    Ok(format!("{} se desinstaló correctamente.", app.display_name))
}

// ---------------------------------------------------------------------------
// De un paquete instalado a su producto, y de ahí a su versión publicada
// ---------------------------------------------------------------------------

/// La familia a la que pertenece un paquete, leída de su nombre completo.
///
/// `Contoso.App_2.0.0.0_x64__abc` es de la familia `Contoso.App_abc`: la
/// identidad y el editor, sin la versión ni la arquitectura que cambian debajo.
pub fn family_in_moniker(moniker: &str) -> Option<String> {
    let parts: Vec<&str> = moniker.split('_').collect();
    if parts.len() < 3 {
        return None;
    }
    let (name, hash) = (parts[0], parts[parts.len() - 1]);
    if name.is_empty() || hash.is_empty() {
        return None;
    }
    Some(format!("{name}_{hash}"))
}

/// La versión que anuncia el nombre completo de un paquete.
pub fn version_in_moniker(moniker: &str) -> Option<String> {
    let version = moniker.split('_').nth(1)?;
    if version.is_empty() || !version.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    Some(version.to_string())
}

/// Lo mínimo que hay que saber de un producto para nombrarlo y dibujarlo.
#[derive(Debug, Clone, Serialize)]
pub struct ProductBrief {
    pub product_id: String,
    pub title: Option<String>,
    pub icon_url: Option<String>,
}

/// De qué producto de la tienda es cada familia de paquetes.
///
/// La búsqueda ya trae esta correspondencia en cada resultado, así que casi
/// siempre se sabe sin preguntar; sólo hace falta salir a la red por una
/// aplicación que ya estaba instalada antes de que la tienda la viera.
static FAMILY_PRODUCTS: Mutex<Option<HashMap<String, ProductBrief>>> = Mutex::new(None);

pub fn remember_family(family: &str, brief: ProductBrief) {
    if family.trim().is_empty() || brief.product_id.trim().is_empty() {
        return;
    }
    let mut cache = FAMILY_PRODUCTS.lock();
    let entry = cache
        .get_or_insert_with(HashMap::new)
        .entry(family.to_lowercase())
        .or_insert_with(|| brief.clone());
    // Un dato nuevo completa lo que ya se sabía, pero nunca lo borra: la
    // búsqueda trae icono y la consulta por familia trae título, y quedarse con
    // lo último visto perdería la mitad.
    entry.product_id = brief.product_id;
    if brief.title.is_some() {
        entry.title = brief.title;
    }
    if brief.icon_url.is_some() {
        entry.icon_url = brief.icon_url;
    }
}

fn remembered_brief(family: &str) -> Option<ProductBrief> {
    FAMILY_PRODUCTS
        .lock()
        .as_ref()
        .and_then(|families| families.get(&family.to_lowercase()).cloned())
}

fn lookup_url(family: &str) -> String {
    format!(
        "https://storeedgefd.dsx.mp.microsoft.com/v9.0/products/lookup\
?idType=PackageFamilyName&productId={family}&market={MARKET}&locale={LOCALE}\
&deviceFamily={DEVICE_FAMILY}"
    )
}

/// El logotipo más grande que publique la ficha del servicio de entrega.
fn logo_in_payload(payload: &Value) -> Option<String> {
    let images = payload.get("Images").and_then(Value::as_array)?;
    images
        .iter()
        .filter(|image| {
            image
                .get("ImageType")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("logo"))
        })
        .filter_map(|image| {
            let url = text_field(image, "Url").or_else(|| text_field(image, "Uri"))?;
            let width = image.get("Width").and_then(Value::as_u64).unwrap_or(0);
            Some((width, url))
        })
        .max_by_key(|(width, _)| *width)
        .map(|(_, url)| {
            if url.starts_with("//") {
                format!("https:{url}")
            } else {
                url
            }
        })
}

/// El producto al que corresponde una familia de paquetes.
pub async fn product_for_family(family: &str) -> Result<ProductBrief, String> {
    if let Some(brief) = remembered_brief(family) {
        return Ok(brief);
    }
    let response = get_json(
        &lookup_url(family),
        "identificar la aplicación en la Microsoft Store",
    )
    .await?;
    let payload = response
        .get("Payload")
        .ok_or_else(|| format!("La Microsoft Store no reconoce el paquete {family}."))?;
    let product_id = payload
        .get("ProductId")
        .and_then(Value::as_str)
        .map(str::to_uppercase)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("La Microsoft Store no reconoce el paquete {family}."))?;

    let brief = ProductBrief {
        product_id,
        title: text_field(payload, "Title"),
        icon_url: logo_in_payload(payload),
    };
    remember_family(family, brief.clone());
    Ok(brief)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PublishedPackageVersion {
    version: String,
    is_bundle: bool,
    /// Versión del paquete interior que Windows registra. Algunos productos
    /// numeran el bundle con otra escala por completo; sirve de respaldo si
    /// Get-AppxPackage no conserva la identidad exterior instalada.
    inner_version: Option<String>,
}

fn is_bundle(package: &StorePackage) -> bool {
    matches!(
        package.file_type.trim().to_ascii_lowercase().as_str(),
        "appxbundle" | "msixbundle"
    )
}

/// La identidad que el canal elegido publica para esta familia. En un bundle,
/// su versión externa puede ser deliberadamente distinta de la versión del
/// paquete de arquitectura que Windows registra y enseña al usuario. Va con el
/// paquete que la publica.
async fn published_package_version(
    family: &str,
    product_id: &str,
    ring: &str,
    arch: &str,
) -> Result<Option<(PublishedPackageVersion, StorePackage)>, String> {
    let packages = packages(product_id, ring, arch).await?;
    let mut newest: Option<(PublishedPackageVersion, StorePackage)> = None;
    let mut newest_inner: Option<String> = None;
    for package in packages.iter().filter(|package| !package.is_dependency) {
        if family_in_moniker(&package.file_name).as_deref() != Some(family) {
            continue;
        }
        let Some(version) = version_in_moniker(&package.file_name) else {
            continue;
        };
        if !is_bundle(package)
            && newest_inner.as_ref().is_none_or(|current| {
                crate::detect::is_newer(&version, current).unwrap_or(false)
            })
        {
            newest_inner = Some(version.clone());
        }
        let replace = match newest.as_ref() {
            None => true,
            Some((current, _)) => {
                crate::detect::is_newer(&version, &current.version).unwrap_or(false)
            }
        };
        if replace {
            newest = Some((
                PublishedPackageVersion {
                    version,
                    is_bundle: is_bundle(package),
                    inner_version: None,
                },
                package.clone(),
            ));
        }
    }
    if let Some((published, _)) = newest.as_mut() {
        published.inner_version = newest_inner;
    }
    Ok(newest)
}

fn comparable_versions<'a>(
    installed: &'a InstalledApp,
    published: &'a PublishedPackageVersion,
) -> Option<(&'a str, &'a str)> {
    if published.is_bundle {
        match installed.bundle_version.as_deref() {
            Some(installed_bundle) => Some((published.version.as_str(), installed_bundle)),
            None => published
                .inner_version
                .as_deref()
                .map(|inner| (inner, installed.version.as_str())),
        }
    } else {
        Some((published.version.as_str(), installed.version.as_str()))
    }
}

fn update_available(installed: &InstalledApp, published: &PublishedPackageVersion) -> bool {
    comparable_versions(installed, published)
        .and_then(|(remote, local)| crate::detect::is_newer(remote, local))
        .unwrap_or(false)
}

/// Lo que se sabe de una aplicación instalada tras preguntar por su producto.
#[derive(Debug, Clone, Serialize)]
pub struct UpdateReport {
    pub family: String,
    pub product_id: Option<String>,
    /// El nombre y el icono con los que la tienda publica la aplicación. El
    /// equipo por sí solo no los conoce, así que las tarjetas de lo instalado
    /// los estrenan cuando termina esta comprobación.
    pub title: Option<String>,
    pub icon_url: Option<String>,
    pub installed_version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
    /// Por qué no se pudo comprobar, cuando no se pudo. Se dice en voz baja:
    /// una aplicación que la tienda no reconoce no es un error del usuario.
    pub error: Option<String>,
}

/// Comprueba, para cada familia, si el canal publica algo más nuevo.
///
/// Cada aplicación cuesta dos viajes al servicio de entrega, así que van de
/// cuatro en cuatro: en serie una biblioteca corriente tardaría medio minuto, y
/// todas a la vez es más de lo que ese servicio agradece.
///
/// `on_progress` recibe cuántas van y cuántas son, para que la interfaz pueda
/// decir «7 de 17» en vez de un «consultando» sin final a la vista.
pub async fn scan_updates(
    families: Vec<String>,
    ring: &str,
    arch: &str,
    on_progress: impl Fn(usize, usize) + Send + Sync,
) -> Vec<UpdateReport> {
    use futures_util::StreamExt;

    // Lo instalado puede costar un PowerShell si su caché ha caducado: fuera
    // de los hilos que atienden las consultas de red.
    let installed = tokio::task::spawn_blocking(installed_apps)
        .await
        .unwrap_or_default();
    let index = index_by_family(&installed);
    let total = families.len();
    let mut done = 0;
    on_progress(done, total);
    let ring = normalize_ring(ring).to_string();
    let arch = arch.to_string();

    // La sesión se abre una sola vez, antes de repartir el trabajo.
    if let Err(error) = cookie().await {
        crate::logger::warn(
            "msstore",
            format!("No se pudo abrir sesión con el servicio de entrega: {error}"),
        );
    }

    futures_util::stream::iter(families.into_iter().map(|family| {
        // Las consultas en paralelo leen la misma lista. Copiarla para cada
        // familia duplicaba todas las rutas y nombres N veces.
        let installed_app = index.get(&family.to_ascii_lowercase()).copied();
        let ring = ring.clone();
        let arch = arch.clone();
        async move {
            let installed_version = installed_app
                .map(|app| app.version.clone())
                .unwrap_or_default();

            let mut report = UpdateReport {
                family: family.clone(),
                product_id: None,
                title: None,
                icon_url: None,
                installed_version,
                latest_version: None,
                update_available: false,
                error: None,
            };

            let brief = match product_for_family(&family).await {
                Ok(brief) => brief,
                Err(error) => {
                    report.error = Some(error);
                    return report;
                }
            };
            let product_id = brief.product_id.clone();
            report.product_id = Some(product_id.clone());
            report.title = brief.title;
            report.icon_url = brief.icon_url;

            match published_package_version(&family, &product_id, &ring, &arch).await {
                Ok(published) => {
                    if let Some((latest, current)) = installed_app
                        .zip(published.as_ref())
                        .and_then(|(installed, (published, _))| {
                            comparable_versions(installed, published)
                        })
                    {
                        // La tarjeta debe enseñar la misma identidad que se ha
                        // comparado. Mezclar la versión exterior del bundle con
                        // la interior instalada reproduce un salto inexistente.
                        report.installed_version = current.to_string();
                        report.latest_version = Some(latest.to_string());
                    }
                    report.update_available = installed_app
                        .zip(published.as_ref())
                        .is_some_and(|(installed, (published, _))| {
                            update_available(installed, published)
                        });
                    // Mientras Microsoft publica una versión, unas consultas ya
                    // la listan y su archivo todavía no existe: avisar de ella
                    // era ofrecer una actualización que siempre fallaba. Con
                    // el instalador oficial la descarga no pasa por aquí.
                    if let Some((published, package)) =
                        published.as_ref().filter(|_| report.update_available)
                    {
                        if !uses_official_store_installer(&product_id, &ring)
                            && !file_offered(package, &ring).await
                        {
                            crate::logger::info(
                                "msstore",
                                format!(
                                    "{family}: la Microsoft Store anuncia {} pero todavía no ofrece su archivo; no se avisa hasta que lo haga.",
                                    published.version
                                ),
                            );
                            report.update_available = false;
                        }
                    }
                    if report.latest_version.is_none() {
                        report.latest_version = published.map(|(published, _)| published.version);
                    }
                }
                Err(error) => report.error = Some(error),
            }
            report
        }
    }))
    .buffer_unordered(4)
    .inspect(|_| {
        done += 1;
        on_progress(done, total);
    })
    .collect()
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Habla de verdad con los tres servicios de Microsoft.
    ///
    /// Fuera de la suite porque necesita red, pero se conserva porque comprueba
    /// lo único que ninguna prueba con datos falsos puede: que la conversación
    /// llega a establecerse, incluida la del servicio de entrega, que exige una
    /// raíz que no está en el juego público.
    ///
    /// `cargo test --release --lib -- --ignored --nocapture sonda_servicios`
    #[test]
    #[ignore]
    fn sonda_servicios() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            match search("terminal").await {
                Ok(productos) => println!(
                    "  [apps.microsoft.com] OK {} resultados; el primero: {:?}",
                    productos.len(),
                    productos.first().map(|p| &p.title)
                ),
                Err(error) => panic!("apps.microsoft.com falló: {error}"),
            }

            match cookie().await {
                Ok(valor) => println!("  [fe3.delivery] OK sesión de {} caracteres", valor.len()),
                Err(error) => panic!("el servicio de entrega falló: {error}"),
            }

            match product_for_family("Microsoft.WindowsStore_8wekyb3d8bbwe").await {
                Ok(brief) => println!(
                    "  [storeedgefd] OK producto={} título={:?}",
                    brief.product_id, brief.title
                ),
                Err(error) => panic!("storeedgefd falló: {error}"),
            }

            let paquetes = match packages("9WZDNCRFJBMP", "RP", "auto").await {
                Ok(paquetes) => {
                    println!("  [paquetes] OK {} para la tienda:", paquetes.len());
                    for paquete in paquetes.iter().take(4) {
                        println!(
                            "      {} | dependencia={} | {} bytes",
                            paquete.file_name, paquete.is_dependency, paquete.size
                        );
                    }
                    paquetes
                }
                Err(error) => panic!("la lista de paquetes falló: {error}"),
            };

            // El último paso de red antes de descargar: canjear la identidad de
            // un paquete por su enlace firmado. Se pide un solo byte para
            // comprobar que el enlace sirve sin bajarse nada.
            let paquete = paquetes
                .iter()
                .find(|paquete| !paquete.is_dependency)
                .expect("la tienda publica al menos su propio paquete");
            let url = download_url(paquete, "RP")
                .await
                .unwrap_or_else(|error| panic!("el canje del enlace falló: {error}"));
            let host = url::Url::parse(&url)
                .ok()
                .and_then(|parsed| parsed.host_str().map(str::to_string))
                .unwrap_or_default();
            // Con el cliente general, que es el que descarga de verdad.
            let respuesta = download::http_client()
                .unwrap()
                .get(&url)
                .header("range", "bytes=0-0")
                .send()
                .await
                .unwrap_or_else(|error| panic!("el enlace no se pudo abrir: {}", describe(&error)));
            println!(
                "  [descarga] OK {} desde {host} ({} bytes anunciados)",
                respuesta.status(),
                paquete.size
            );
        });
    }

    #[test]
    fn el_identificador_dice_de_que_clase_es_el_producto() {
        assert_eq!(
            ProductKind::from_product_id("9WZDNCRFJ3PZ"),
            Some(ProductKind::Uwp)
        );
        assert_eq!(
            ProductKind::from_product_id("XPDC2RH70K22MN"),
            Some(ProductKind::Win32)
        );
        assert_eq!(ProductKind::from_product_id("firefox"), None);
    }

    #[test]
    fn un_identificador_se_limpia_antes_de_usarlo() {
        assert_eq!(normalize_product_id(" 9wzdncrfj3pz ").unwrap(), "9WZDNCRFJ3PZ");
        // Puntuación y sobrantes tras la primera coma.
        assert_eq!(
            normalize_product_id("9WZDNCRFJ3PZ, 9NBLGGH4NNS1").unwrap(),
            "9WZDNCRFJ3PZ"
        );
        assert!(normalize_product_id("").is_err());
        assert!(normalize_product_id("notepad").is_err());
    }

    #[test]
    fn una_direccion_de_la_tienda_lleva_dentro_el_producto() {
        assert_eq!(
            product_id_in_query("https://apps.microsoft.com/detail/9NBLGGH4NNS1?hl=es-es").as_deref(),
            Some("9NBLGGH4NNS1")
        );
        assert_eq!(
            product_id_in_query("XPDC2RH70K22MN").as_deref(),
            Some("XPDC2RH70K22MN")
        );
        // Una búsqueda normal se queda como búsqueda.
        assert_eq!(product_id_in_query("visual studio code"), None);
        assert_eq!(product_id_in_query("https://example.com/9NBLGGH4NNS1"), None);
    }

    #[test]
    fn el_canal_se_normaliza_y_tiene_nombre_visible() {
        assert_eq!(normalize_ring("retail"), "Retail");
        assert_eq!(normalize_ring("RP"), "RP");
        assert_eq!(normalize_ring("wif"), "WIF");
        // Cualquier cosa que no se reconozca cae en el canal por defecto.
        assert_eq!(normalize_ring("otro"), DEFAULT_RING);
        assert_eq!(ring_label("wis"), "Insider Slow");
    }

    #[test]
    fn la_arquitectura_se_lee_del_nombre_del_paquete() {
        assert_eq!(architecture_in("Microsoft.App_1.0_x64__8wekyb3d8bbwe"), "x64");
        assert_eq!(architecture_in("Microsoft.App_1.0_arm64__8wekyb3d8bbwe"), "arm64");
        assert_eq!(architecture_in("Microsoft.App_1.0_x86__8wekyb3d8bbwe"), "x86");
        assert_eq!(architecture_in("Microsoft.App_1.0_neutral"), "neutral");
        // Sin ninguna pista, se supone que sirve para cualquier equipo.
        assert_eq!(architecture_in("Microsoft.App_1.0"), "neutral");
    }

    fn package(arch: &str, is_dependency: bool) -> StorePackage {
        StorePackage {
            product_id: "9TEST".into(),
            kind: ProductKind::Uwp.as_str(),
            is_dependency,
            uri: String::new(),
            arch: arch.into(),
            file_name: format!("paquete_{arch}"),
            file_type: "msix".into(),
            size: 0,
            digest: None,
            digest_algorithm: None,
            file_digest: None,
            update_id: Some("id".into()),
            revision_number: Some("1".into()),
            silent_args: None,
        }
    }

    #[test]
    fn se_descartan_los_paquetes_que_este_equipo_no_puede_instalar() {
        let all = vec![
            package("x64", false),
            package("arm64", false),
            package("neutral", false),
            package("x86", true),
            package("x86", false),
        ];
        let kept: Vec<String> = filter_by_arch(all.clone(), "x64")
            .into_iter()
            .map(|package| format!("{}{}", package.arch, if package.is_dependency { "-dep" } else { "" }))
            .collect();
        // El framework de 32 bits acompaña a la aplicación de 64; el programa
        // de 32 bits suelto, no.
        assert_eq!(kept, vec!["x64", "neutral", "x86-dep"]);
        assert_eq!(filter_by_arch(all, "all").len(), 5);
    }

    #[test]
    fn entre_dos_publicaciones_del_mismo_archivo_gana_la_revision_alta() {
        let publicacion = |id: &str, revision: &str| UwpCandidate {
            package: StorePackage {
                update_id: Some(id.into()),
                revision_number: Some(revision.into()),
                ..package("x64", false)
            },
            identity_name: Some("OpenAI.Codex".into()),
            // El archivo es el mismo en las dos, así que su marca de
            // publicación tampoco las distingue: sólo la revisión dice cuál
            // sigue teniendo archivos que descargar.
            modified: Some("2026-08-31T10:00:00Z".into()),
            rank: None,
        };
        let publicadas: HashMap<String, UwpCandidate> = [
            ("superseded".to_string(), publicacion("superseded", "1")),
            ("viva".to_string(), publicacion("viva", "7")),
        ]
        .into_iter()
        .collect();

        let elegidas = latest_of_each(publicadas);
        assert_eq!(elegidas.len(), 1);
        assert_eq!(elegidas[0].update_id.as_deref(), Some("viva"));
    }

    /// Rangos, fechas y versiones tal y como los publica la tienda: en cada
    /// producto, uno de los otros dos criterios elegía mal.
    #[test]
    fn entre_publicaciones_del_mismo_paquete_manda_el_rango_de_la_tienda() {
        let elegida = |identidad: &str, arch: &str, publicadas: &[(&str, &str, u64)]| {
            let candidatas: HashMap<String, UwpCandidate> = publicadas
                .iter()
                .map(|(version, modified, rank)| {
                    let candidata = UwpCandidate {
                        package: StorePackage {
                            file_name: format!("{identidad}_{version}_{arch}__8wekyb3d8bbwe"),
                            update_id: Some(version.to_string()),
                            ..package(arch, false)
                        },
                        identity_name: Some(identidad.into()),
                        modified: Some(modified.to_string()),
                        rank: Some(*rank),
                    };
                    (version.to_string(), candidata)
                })
                .collect();
            let elegidas = latest_of_each(candidatas);
            assert_eq!(elegidas.len(), 1);
            elegidas[0].update_id.clone().unwrap()
        };

        // La rama 8000 se republicó después que la 8002: por fecha ganaba la
        // que ya es más antigua que la instalada.
        assert_eq!(
            elegida(
                "MicrosoftCorporationII.WinAppRuntime.Singleton",
                "x64",
                &[
                    ("8002.5.1.0", "2026-09-16T20:52:26Z", 30092),
                    ("8000.994.2142.0", "2026-09-24T19:21:20Z", 30062),
                ],
            ),
            "8002.5.1.0"
        );
        // Los bundles de 2018 llevan un número mayor que el actual: por
        // versión ganaba uno que Windows se niega a instalar.
        assert_eq!(
            elegida(
                "Microsoft.XboxIdentityProvider",
                "neutral",
                &[
                    ("12.130.16001.0", "2025-10-16T22:45:12Z", 30025),
                    ("2017.523.613.1070", "2018-04-07T05:49:58Z", 30013),
                    ("2017.523.613.1000", "2018-04-07T05:49:58Z", 30003),
                ],
            ),
            "12.130.16001.0"
        );
    }

    #[test]
    fn un_paquete_sin_archivo_publicado_se_explica_sin_huellas() {
        let anunciado = StorePackage {
            file_name: "MicrosoftCorporationII.WinAppRuntime.Singleton_8002.6.4.0_x64__8wekyb3d8bbwe"
                .into(),
            file_digest: Some("n4X57pQlCQ2VLXndBB2W5sK3qn4=".into()),
            ..package("x64", false)
        };
        let aviso = unavailable_package(&anunciado);
        assert!(aviso.contains("8002.6.4.0 de MicrosoftCorporationII.WinAppRuntime.Singleton"));
        assert!(!aviso.contains("n4X57"));
        // Sin ningún archivo en la respuesta no hay enlace que elegir.
        let vacia = "<GetExtendedUpdateInfo2Response><FileLocations/></GetExtendedUpdateInfo2Response>";
        assert!(digests_in(vacia).is_empty());
        assert!(parse_download_url(vacia, Some("n4X57pQlCQ2VLXndBB2W5sK3qn4=")).is_err());
    }

    #[test]
    fn de_varios_instaladores_clasicos_se_ejecuta_uno_solo() {
        let win32 = |arch: &str| StorePackage {
            kind: ProductKind::Win32.as_str(),
            product_id: "XPTEST".into(),
            file_type: "exe".into(),
            ..package(arch, false)
        };
        // El de la arquitectura pedida gana.
        let chosen = best_win32(vec![win32("neutral"), win32("x64"), win32("x86")], "x64");
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].arch, "x64");
        // Sin uno exacto, el que sirve para cualquier equipo.
        let chosen = best_win32(vec![win32("x86"), win32("neutral")], "x64");
        assert_eq!(chosen[0].arch, "neutral");
        // Y sin ninguno de los dos, no se descarta lo único que hay.
        let chosen = best_win32(vec![win32("x86"), win32("arm")], "x64");
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].arch, "x86");
    }

    #[test]
    fn las_dependencias_se_instalan_antes_que_la_aplicacion() {
        let packages = vec![
            package("x64", false),
            package("x86", true),
            package("x64", true),
        ];
        let ordered: Vec<bool> = install_order(&packages)
            .into_iter()
            .map(|package| package.is_dependency)
            .collect();
        assert_eq!(ordered, vec![true, true, false]);
    }

    #[test]
    fn el_nombre_guardado_lleva_siempre_su_extension() {
        let mut package = package("x64", false);
        assert_eq!(package.stored_name(), "paquete_x64.msix");
        package.file_name = "Microsoft.App_1.0_x64__hash.msix".into();
        assert_eq!(package.stored_name(), "Microsoft.App_1.0_x64__hash.msix");
        package.file_name = String::new();
        assert_eq!(package.stored_name(), "package_9TEST.msix");
    }

    #[test]
    fn el_arbol_xml_lee_atributos_texto_y_entidades() {
        let document = xml::parse(
            r#"<s:Envelope xmlns:s="http://x"><Body><Url>https://a/b?c=1&amp;d=2</Url>
               <File FileName="app.msix" Size="42"><AdditionalDigest Algorithm="SHA256">abc</AdditionalDigest></File>
               </Body></s:Envelope>"#,
        )
        .unwrap();
        let body = document.path(&["Envelope", "Body"]).unwrap();
        // La entidad se resuelve: una dirección con parámetros llega entera.
        assert_eq!(body.text_of("Url").as_deref(), Some("https://a/b?c=1&d=2"));
        let file = body.child("File").unwrap();
        assert_eq!(file.attr("FileName"), Some("app.msix"));
        assert_eq!(file.attr("Size"), Some("42"));
        assert_eq!(
            file.child("AdditionalDigest").unwrap().inner_text().trim(),
            "abc"
        );
    }

    #[test]
    fn se_prefiere_la_huella_sha256_a_la_historica() {
        let document = xml::parse(
            r#"<File Digest="viejo" DigestAlgorithm="SHA1">
                 <AdditionalDigest Algorithm="SHA1">otro</AdditionalDigest>
                 <AdditionalDigest Algorithm="SHA-256">nuevo</AdditionalDigest>
               </File>"#,
        )
        .unwrap();
        let file = document.child("File").unwrap();
        let (digest, algorithm) = preferred_digest(file);
        assert_eq!(digest.as_deref(), Some("nuevo"));
        assert_eq!(algorithm.as_deref(), Some("SHA-256"));

        // Sin SHA-256 se conserva lo que haya, para no quedarse sin comprobar.
        let solo_sha1 = xml::parse(r#"<File Digest="viejo" DigestAlgorithm="SHA1"/>"#).unwrap();
        let (digest, algorithm) = preferred_digest(solo_sha1.child("File").unwrap());
        assert_eq!(digest.as_deref(), Some("viejo"));
        assert_eq!(algorithm.as_deref(), Some("SHA1"));
    }

    const SYNC_RESPONSE: &str = r#"
<Envelope><Body><SyncUpdatesResponse><SyncUpdatesResult>
  <ExtendedUpdateInfo><Updates>
    <Update>
      <ID>1</ID>
      <Xml>
        <ExtendedProperties PackageIdentityName="Contoso.App" IsAppxFramework="false" />
        <Files><File FileName="app.msix" InstallerSpecificIdentifier="Contoso.App_1.0.0.0_x64__abc" Digest="ZGlnZXN0" DigestAlgorithm="SHA1" Size="120" Modified="2024-01-02T03:04:05.000" /></Files>
      </Xml>
    </Update>
    <Update>
      <ID>2</ID>
      <Xml>
        <ExtendedProperties PackageIdentityName="Contoso.App" IsAppxFramework="false" />
        <Files><File FileName="app.msix" InstallerSpecificIdentifier="Contoso.App_2.0.0.0_x64__abc" Digest="c2hhMQ==" DigestAlgorithm="SHA1" Size="130" Modified="2025-06-07T08:09:10.000">
          <AdditionalDigest Algorithm="SHA256">c2hhMjU2</AdditionalDigest>
        </File></Files>
      </Xml>
    </Update>
    <Update>
      <ID>3</ID>
      <Xml>
        <ExtendedProperties PackageIdentityName="Contoso.Runtime" IsAppxFramework="true" />
        <Files><File FileName="runtime.appx" InstallerSpecificIdentifier="Contoso.Runtime_1.0.0.0_x86__abc" Size="10" Modified="2024-01-01T00:00:00.000" /></Files>
      </Xml>
    </Update>
    <Update>
      <ID>4</ID>
      <Xml>
        <ExtendedProperties PackageIdentityName="Contoso.Secret" IsAppxFramework="false" />
        <Files><File FileName="app.eappx" InstallerSpecificIdentifier="Contoso.Secret_1.0.0.0_x64__abc" Size="10" /></Files>
      </Xml>
    </Update>
    <Update>
      <ID>5</ID>
      <Xml>
        <ExtendedProperties PackageIdentityName="Microsoft.Advertising" IsAppxFramework="false" />
        <Files><File FileName="ads.appx" InstallerSpecificIdentifier="Microsoft.Advertising.Xaml_1.0_x64__abc" Size="10" /></Files>
      </Xml>
    </Update>
  </Updates></ExtendedUpdateInfo>
  <NewUpdates>
    <UpdateInfo><ID>1</ID><Xml>
      <UpdateIdentity UpdateID="u-1" RevisionNumber="1" />
      <ApplicabilityRules><Metadata><AppxPackageMetadata><AppxMetadata PackageMoniker="Contoso.App_1.0.0.0_x64__abc" /></AppxPackageMetadata></Metadata></ApplicabilityRules>
    </Xml></UpdateInfo>
    <UpdateInfo><ID>2</ID><Xml>
      <UpdateIdentity UpdateID="u-2" RevisionNumber="3" />
      <ApplicabilityRules><Metadata><AppxPackageMetadata><AppxMetadata PackageMoniker="Contoso.App_2.0.0.0_x64__abc" /></AppxPackageMetadata></Metadata></ApplicabilityRules>
    </Xml></UpdateInfo>
    <UpdateInfo><ID>3</ID><Xml>
      <UpdateIdentity UpdateID="u-3" RevisionNumber="1" />
      <ApplicabilityRules><Metadata><AppxPackageMetadata><AppxMetadata PackageMoniker="Contoso.Runtime_1.0.0.0_x86__abc" /></AppxPackageMetadata></Metadata></ApplicabilityRules>
    </Xml></UpdateInfo>
    <UpdateInfo><ID>5</ID><Xml>
      <UpdateIdentity UpdateID="u-5" RevisionNumber="1" />
      <ApplicabilityRules><Metadata><AppxPackageMetadata><AppxMetadata PackageMoniker="Microsoft.Advertising.Xaml_1.0_x64__abc" /></AppxPackageMetadata></Metadata></ApplicabilityRules>
    </Xml></UpdateInfo>
  </NewUpdates>
</SyncUpdatesResult></SyncUpdatesResponse></Body></Envelope>"#;

    #[test]
    fn de_la_respuesta_salen_los_paquetes_instalables_y_solo_esos() {
        let packages = parse_package_list(SYNC_RESPONSE, "9TEST").unwrap();
        let names: Vec<&str> = packages
            .iter()
            .map(|package| package.file_name.as_str())
            .collect();
        // La versión antigua, el paquete cifrado, la publicidad y el paquete sin
        // identidad se quedan fuera; el framework entra marcado como tal.
        assert_eq!(
            names,
            vec![
                "Contoso.App_2.0.0.0_x64__abc",
                "Contoso.Runtime_1.0.0.0_x86__abc"
            ]
        );

        let app = &packages[0];
        assert_eq!(app.arch, "x64");
        assert_eq!(app.size, 130);
        assert_eq!(app.update_id.as_deref(), Some("u-2"));
        assert_eq!(app.revision_number.as_deref(), Some("3"));
        assert_eq!(app.file_type, "msix");
        // El SHA-1 selecciona el enlace; el SHA-256 comprueba lo descargado.
        // Confundirlos fue la causa de descargar otro archivo al actualizar.
        assert_eq!(app.file_digest.as_deref(), Some("c2hhMQ=="));
        assert_eq!(app.digest.as_deref(), Some("c2hhMjU2"));
        assert_eq!(app.digest_algorithm.as_deref(), Some("SHA256"));
        assert!(!app.is_dependency);
        assert!(packages[1].is_dependency);
    }

    #[test]
    fn una_respuesta_sin_paquetes_no_es_un_error() {
        assert!(parse_package_list("<Envelope><Body/></Envelope>", "9TEST")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn el_enlace_de_descarga_se_elige_por_su_huella() {
        let response = r#"
<GetExtendedUpdateInfo2Response><GetExtendedUpdateInfo2Result><FileLocations>
  <FileLocation><FileDigest>uno</FileDigest><Url>https://uno/a.msix</Url></FileLocation>
  <FileLocation><FileDigest>dos</FileDigest><Url>https://dos/b.msix?t=1&amp;s=2</Url></FileLocation>
</FileLocations></GetExtendedUpdateInfo2Result></GetExtendedUpdateInfo2Response>"#;
        assert_eq!(
            parse_download_url(response, Some("dos")).unwrap(),
            "https://dos/b.msix?t=1&s=2"
        );
        // Sin huella con la que desempatar, la primera es la respuesta.
        assert_eq!(
            parse_download_url(response, None).unwrap(),
            "https://uno/a.msix"
        );
        // Con huella conocida jamás se cae silenciosamente al primer archivo.
        assert!(parse_download_url(response, Some("otro")).is_err());
        assert!(parse_download_url("<vacio/>", None).is_err());
    }

    #[test]
    fn sha1_y_sha256_dan_los_valores_conocidos() {
        assert_eq!(
            hex(&sha1_bytes(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&sha1_bytes(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        // Una entrada de más de un bloque, donde el relleno importa.
        assert_eq!(
            hex(&sha1_bytes(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        use sha2::Digest;
        assert_eq!(
            hex(&sha2::Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn la_huella_se_acepta_en_hexadecimal_y_en_base64() {
        let directory = std::env::temp_dir().join("winslim-msstore-test");
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("huella.bin");
        std::fs::write(&file, b"abc").unwrap();

        // Win32 la publica ya en hexadecimal.
        assert!(verify_digest(
            &file,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "SHA256"
        )
        .unwrap());
        // UWP la publica en base64, y a veces nombra el algoritmo con guion.
        assert!(verify_digest(&file, "qZk+NkcGgWq6PiVxeFDCbJzQ2J0=", "SHA-1").unwrap());
        // Una huella que no cuadra se rechaza, y un algoritmo desconocido
        // tampoco puede darse por bueno.
        assert!(!verify_digest(&file, "qZk+NkcGgWq6PiVxeFDCbJzQ2J0=", "SHA256").unwrap());
        assert!(!verify_digest(&file, "loquesea", "MD5").unwrap());
        assert!(!verify_digest(&file, "  ", "SHA256").unwrap());

        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn el_error_de_powershell_conserva_los_acentos() {
        use base64::Engine;

        let message = "Ya está instalada una versión superior de este paquete.";
        let encoded = base64::engine::general_purpose::STANDARD.encode(message);
        assert_eq!(
            decode_powershell_error(format!("WINSLIM_UTF8:{encoded}\r\n").as_bytes()),
            message
        );
        assert_eq!(decode_powershell_error(b"plain error\r\n"), "plain error");
    }

    #[test]
    fn una_dependencia_appx_mas_antigua_no_aborta_la_instalacion() {
        assert!(is_newer_appx_already_installed(
            "Error de implementación con HRESULT: 0x80073D06. Ya está instalada una versión superior."
        ));
        assert!(is_newer_appx_already_installed(
            "Deployment failed with HRESULT: 0x80073d06"
        ));
        assert!(!is_newer_appx_already_installed(
            "Error de implementación con HRESULT: 0x80073CF9"
        ));
    }

    #[test]
    fn un_framework_desplegado_a_la_vez_se_reintenta() {
        // El mensaje real de una actualización múltiple en una ISO limpia.
        assert!(is_transient_deployment_conflict(
            "Error de implementación con HRESULT: 0x80073CF9, Error en la instalación. \
Póngase en contacto con el proveedor de software.\r\n\r\nError 0x80070490 en la operación \
de implementación de Add con el volumen C: en el paquete \
Microsoft.VCLibs.140.00_14.0.33519.0_x64__8wekyb3d8bbwe"
        ));
        assert!(is_transient_deployment_conflict(
            "Deployment failed with HRESULT: 0x80073D02"
        ));
        // Un 0x80073CF9 sin causa de concurrencia es un error de verdad.
        assert!(!is_transient_deployment_conflict(
            "Error de implementación con HRESULT: 0x80073CF9, Error en la instalación."
        ));
        assert!(!is_transient_deployment_conflict(
            "Deployment failed with HRESULT: 0x80073D06"
        ));
    }

    #[test]
    fn la_comprobacion_posterior_exige_la_version_pedida_o_una_superior() {
        assert!(version_reaches("22607.1401.6.0", "22607.1401.6.0"));
        assert!(version_reaches("22607.1401.7.0", "22607.1401.6.0"));
        assert!(!version_reaches("11809.1001.7.0", "22607.1401.6.0"));
    }

    #[test]
    fn un_bundle_se_compara_con_su_identidad_exterior_y_no_con_el_paquete_interno() {
        let installed = InstalledApp {
            family: "Microsoft.DesktopAppInstaller_8wekyb3d8bbwe".into(),
            full_name: "Microsoft.DesktopAppInstaller_1.29.290.0_x64__8wekyb3d8bbwe".into(),
            name: "Microsoft.DesktopAppInstaller".into(),
            display_name: "App Installer".into(),
            version: "1.29.290.0".into(),
            bundle_version: Some("2026.728.1707.0".into()),
            install_location: String::new(),
            can_uninstall: false,
            launch_target: None,
        };
        let same_bundle = PublishedPackageVersion {
            version: "2026.728.1707.0".into(),
            is_bundle: true,
            inner_version: Some("1.29.290.0".into()),
        };
        let newer_bundle = PublishedPackageVersion {
            version: "2026.729.1.0".into(),
            is_bundle: true,
            inner_version: Some("1.29.291.0".into()),
        };

        assert!(!update_available(&installed, &same_bundle));
        assert!(update_available(&installed, &newer_bundle));
        assert_eq!(installed.version, "1.29.290.0");
    }

    #[test]
    fn un_bundle_sin_identidad_instalada_se_compara_con_su_paquete_interior() {
        let installed = InstalledApp {
            family: "Microsoft.XboxIdentityProvider_8wekyb3d8bbwe".into(),
            full_name: "Microsoft.XboxIdentityProvider_12.130.16001.0_x64__8wekyb3d8bbwe".into(),
            name: "Microsoft.XboxIdentityProvider".into(),
            display_name: "Xbox Identity Provider".into(),
            version: "12.130.16001.0".into(),
            bundle_version: None,
            install_location: String::new(),
            can_uninstall: true,
            launch_target: None,
        };
        let same_release = PublishedPackageVersion {
            version: "2017.523.613.1000".into(),
            is_bundle: true,
            inner_version: Some("12.130.16001.0".into()),
        };
        let newer_release = PublishedPackageVersion {
            version: "2018.100.1.0".into(),
            is_bundle: true,
            inner_version: Some("12.131.1.0".into()),
        };
        let incomparable_release = PublishedPackageVersion {
            version: "2017.523.613.1000".into(),
            is_bundle: true,
            inner_version: None,
        };

        assert!(!update_available(&installed, &same_release));
        assert!(update_available(&installed, &newer_release));
        assert!(!update_available(&installed, &incomparable_release));
        assert_eq!(
            comparable_versions(&installed, &same_release),
            Some(("12.130.16001.0", "12.130.16001.0"))
        );
    }

    #[test]
    fn los_componentes_de_store_estables_usan_su_instalador_oficial() {
        assert!(uses_official_store_installer("9wzdncrfjbmp", "Retail"));
        assert!(uses_official_store_installer("9NBLGGH4LS1F", "retail"));
        assert!(!uses_official_store_installer("9WZDNCRFJBMP", "RP"));
        assert!(!uses_official_store_installer("9NBLGGH4NNS1", "Retail"));
    }

    #[test]
    fn la_orden_oficial_es_exacta_silenciosa_y_no_interactiva() {
        let expected = [
            "install",
            "--id",
            "9WZDNCRFJBMP",
            "--source",
            "msstore",
            "--exact",
            "--silent",
            "--accept-package-agreements",
            "--accept-source-agreements",
            "--disable-interactivity",
            "--force",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        assert_eq!(official_store_install_args(" 9wzdncrfjbmp "), expected);
    }

    #[test]
    fn de_la_ficha_win32_salen_los_instaladores_con_sus_modificadores() {
        let details = serde_json::json!({
            "installer": {
                "architectures": {
                    "x64": {
                        "sourceUri": "https://ejemplo.test/app-x64.exe",
                        "hash": "AABBCC",
                        "args": "\"/silent\" /norestart"
                    },
                    "arm64": { "sourceUri": "" }
                }
            }
        });
        let packages = win32_packages_from_details("XPTEST", &details);
        assert_eq!(packages.len(), 1);
        let package = &packages[0];
        assert_eq!(package.arch, "x64");
        assert_eq!(package.file_name, "app-x64.exe");
        assert_eq!(package.file_type, "exe");
        assert_eq!(package.digest.as_deref(), Some("aabbcc"));
        assert_eq!(package.digest_algorithm.as_deref(), Some("SHA256"));
        assert_eq!(package.silent_args.as_deref(), Some("/silent /norestart"));
    }

    #[test]
    fn del_nombre_de_un_paquete_salen_su_familia_y_su_version() {
        let moniker = "Microsoft.WindowsCalculator_11.2210.0.0_x64__8wekyb3d8bbwe";
        assert_eq!(
            family_in_moniker(moniker).as_deref(),
            Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe")
        );
        assert_eq!(version_in_moniker(moniker).as_deref(), Some("11.2210.0.0"));

        // El nombre completo con el doble guion bajo que usa Windows Update.
        assert_eq!(
            family_in_moniker("Contoso.App_2.0.0.0_x64__abc").as_deref(),
            Some("Contoso.App_abc")
        );
        // Y lo que no es el nombre de un paquete no lo aparenta.
        assert!(family_in_moniker("suelto").is_none());
        assert!(version_in_moniker("Contoso.App_neutral_x64__abc").is_none());
    }

    #[test]
    fn un_paquete_sin_nombre_en_el_menu_inicio_al_menos_se_lee() {
        assert_eq!(friendly_name("Microsoft.WindowsCalculator"), "WindowsCalculator");
        assert_eq!(friendly_name("5319275A.WhatsAppDesktop"), "WhatsAppDesktop");
        assert_eq!(friendly_name("Suelto"), "Suelto");
    }

    #[test]
    fn las_familias_de_un_producto_se_leen_de_la_respuesta() {
        let busqueda = serde_json::json!({
            "packageFamilyNames": ["Microsoft.WindowsTerminal_8wekyb3d8bbwe", "  "]
        });
        assert_eq!(
            package_families_of(&busqueda),
            vec!["Microsoft.WindowsTerminal_8wekyb3d8bbwe"]
        );
        // La ficha del servicio de entrega las nombra en mayúscula inicial.
        let ficha = serde_json::json!({ "PackageFamilyNames": ["Contoso.App_abc"] });
        assert_eq!(package_families_of(&ficha), vec!["Contoso.App_abc"]);
        assert!(package_families_of(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn las_consultas_concurrentes_comparten_la_lectura_de_windows() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cache = Mutex::new(None);
        let reads = AtomicUsize::new(0);
        let start = std::sync::Barrier::new(6);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    start.wait();
                    cached_installed_apps(&cache, || {
                        reads.fetch_add(1, Ordering::SeqCst);
                        Vec::new()
                    });
                });
            }
        });
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn la_lectura_invalidada_en_curso_no_rellena_la_cache() {
        let cache = Mutex::new(None);
        let reads = std::cell::Cell::new(0);
        let scan = || {
            reads.set(reads.get() + 1);
            if reads.get() == 1 {
                // Una instalación termina mientras PowerShell sigue leyendo.
                *cache.lock() = None;
            }
            Vec::new()
        };
        cached_installed_apps(&cache, scan);
        assert_eq!(reads.get(), 2);
        cached_installed_apps(&cache, scan);
        assert_eq!(reads.get(), 2);
        let expired = OnceLock::from((Instant::now() - INSTALLED_TTL, Vec::new()));
        *cache.lock() = Some(Arc::new(expired));
        cached_installed_apps(&cache, scan);
        assert_eq!(reads.get(), 3);
    }

    #[test]
    fn un_resultado_de_busqueda_sabe_si_ya_esta_instalado() {
        let instaladas = vec![
            InstalledApp {
                family: "Microsoft.WindowsTerminal_8wekyb3d8bbwe".into(),
                full_name: "Microsoft.WindowsTerminal_1.22.0_x64__8wekyb3d8bbwe".into(),
                name: "Microsoft.WindowsTerminal".into(),
                display_name: "Terminal".into(),
                version: "1.22.0".into(),
                bundle_version: None,
                install_location: String::new(),
                can_uninstall: true,
                launch_target: None,
            },
            InstalledApp {
                family: "Microsoft.SecHealthUI_8wekyb3d8bbwe".into(),
                full_name: "Microsoft.SecHealthUI_1000.0_x64__8wekyb3d8bbwe".into(),
                name: "Microsoft.SecHealthUI".into(),
                display_name: "Seguridad de Windows".into(),
                version: "1000.0".into(),
                bundle_version: None,
                install_location: String::new(),
                can_uninstall: false,
                launch_target: None,
            },
        ];

        let product = |id: &str, families: &[&str]| StoreProduct {
            product_id: id.into(),
            kind: ProductKind::Uwp.as_str(),
            title: id.into(),
            description: String::new(),
            publisher: String::new(),
            icon_url: None,
            price: "Free".into(),
            family: None,
            package_families: families.iter().map(|f| f.to_string()).collect(),
            installed: false,
            installed_version: None,
            can_uninstall: false,
            installed_family: None,
        };

        let mut products = [
            product("9A", &["Microsoft.WINDOWSTERMINAL_8wekyb3d8bbwe"]),
            product("9B", &["Contoso.Otra_abc"]),
            product("9C", &["Microsoft.SecHealthUI_8wekyb3d8bbwe"]),
            product("9D", &[]),
        ];
        let mut duplicadas = instaladas.clone();
        duplicadas.push(InstalledApp {
            version: "2.0.0".into(),
            ..instaladas[0].clone()
        });
        annotate_installed_with(&mut products, &duplicadas);

        assert!(products[0].installed);
        assert_eq!(products[0].installed_version.as_deref(), Some("1.22.0"));
        assert!(products[0].can_uninstall);
        assert_eq!(
            products[0].installed_family.as_deref(),
            Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe")
        );
        // Lo que no está puesto se queda como estaba.
        assert!(!products[1].installed);
        assert!(!products[3].installed);
        // Y lo que está puesto pero Windows no deja quitar lo dice.
        assert!(products[2].installed);
        assert!(!products[2].can_uninstall);
    }

    #[test]
    fn cada_producto_descarga_en_su_propia_carpeta() {
        let directory = download_dir("9WZDNCRFJ3PZ", "rp");
        assert!(directory.ends_with("RP"));
        assert!(directory
            .to_string_lossy()
            .contains("msstore_9WZDNCRFJ3PZ"));

        let dependency = package("x86", true);
        let path = package_path(&directory, &dependency);
        assert_eq!(path.parent().unwrap().file_name().unwrap(), "Dependencies");
    }
}
