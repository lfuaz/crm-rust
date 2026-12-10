//! Curseurs partagés : relais WebSocket binaire entre les sessions connectées.
//!
//! Client → serveur (binaire, little-endian) :
//!   1  pointeur  : [1][row_id u32][col u16][fx u8][fy u8]          9 octets
//!  10  pointeur hors cellule : [10][x u16][y u16] px dans le contenu de la grille, 5 octets
//!   2  sélection : [2][row_a u32][col_a u16][row_b u32][col_b u16] 13 octets
//!   4  souris hors de la grille (masque pointeur et sélection) : [4] 1 octet
//!   5  verrouille une cellule pour l'éditer : [5][row_id u32][col u16] 7 octets (un verrou par session)
//!   6  libère son verrou : [6]                                     1 octet
//!   8  absent (AFK) : curseur, sélection et verrou masqués        1 octet
//!   9  de retour                                                  1 octet
//!  12  bulle de chat au curseur : [12][texte UTF-8, 0 à 300 octets] ; vide = bulle masquée (éphémère, non rejouée)
//!  11  page affichée : [11][page u16] 3 octets ; pointeurs et sélections (1, 2, 4, 10) ne vont qu'aux sessions de la même page
//! Serveur → clients : même trame avec l'id de session u16 inséré après le type,
//! plus [3][sid u16] quand une session part (ses verrous tombent avec elle)
//! et [7][sid du détenteur u16][row_id u32][col u16], envoyé au seul demandeur, si le verrou est refusé.
//! Un verrou sans activité depuis LOCK_TTL est libéré par le serveur : [6][sid] diffusé à tous, détenteur compris.
//! L'id est posé par le serveur, jamais par le client.
//! Modifications de données (texte JSON, poussées par l'API REST) : cell, row_add, row_del, schema.
//! Présence (rare) en texte JSON : {"type":"join","sid","name","color"}.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
    sync::{
        atomic::{AtomicU16, Ordering},
        Arc, Mutex,
    },
};

use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    response::Response,
    Extension,
};
use serde_json::json;
use tokio::sync::broadcast;

use crate::auth::User;

/// Durée d'inactivité (aucun enregistrement sur la cellule) après laquelle un verrou tombe.
const PTR_MIN: Duration = Duration::from_millis(25);
const LOCK_TTL: Duration = Duration::from_secs(120);
/// Sessions WebSocket simultanées par compte (chaque session peut tenir un verrou).
const MAX_CONN_PER_USER: usize = 8;

#[derive(Clone)]
struct Frame {
    from: u16,
    /// Some(page) : relayée seulement aux sessions affichant cette page (curseurs) ; None : à tous
    page: Option<u16>,
    msg: Message,
}

struct Peer {
    user_id: i64,
    name: String,
    /// verrou d'édition : (id de ligne, nom de colonne, trame diffusée, dernière activité)
    lock: Option<(u32, String, Bytes, Instant)>,
    away: bool,
    page: u16,
    join: String,
    pointer: Option<Bytes>,
    selection: Option<Bytes>,
}

pub struct Hub {
    cols: crate::Cache,
    tx: broadcast::Sender<Frame>,
    peers: Mutex<HashMap<u16, Peer>>,
    next: AtomicU16,
}

impl Hub {
    pub(crate) fn new(cols: crate::Cache) -> Arc<Hub> {
        Arc::new(Hub { cols, tx: broadcast::channel(1024).0, peers: Mutex::default(), next: AtomicU16::new(1) })
    }

    /// Événement de données pour toutes les sessions (from 0 : aucune session ne l'ignore).
    pub fn broadcast(&self, event: serde_json::Value) {
        let _ = self.tx.send(Frame { from: 0, page: None, msg: Message::Text(event.to_string().into()) });
    }

    /// Nom de la personne qui verrouille cette cellule (ou cette ligne si col = None), si ce n'est pas `user_id`.
    /// Un enregistrement du détenteur sur sa cellule repousse l'expiration du verrou.
    pub fn touch_lock(&self, row: i64, col: &str, user_id: i64) {
        for p in self.peers.lock().unwrap().values_mut() {
            if let Some((r, c, _, at)) = &mut p.lock {
                if *r as i64 == row && c == col && p.user_id == user_id {
                    *at = Instant::now();
                }
            }
        }
    }

    /// Tâche de fond : libère les verrous inactifs depuis LOCK_TTL.
    pub fn spawn_lock_sweeper(self: &Arc<Self>) {
        let hub = self.clone();
        let ttl = std::env::var("LOCK_TTL_SECS").ok().and_then(|v| v.parse().ok()).map(Duration::from_secs).unwrap_or(LOCK_TTL);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(10).min(ttl));
            loop {
                tick.tick().await;
                let expired: Vec<u16> = hub
                    .peers
                    .lock()
                    .unwrap()
                    .iter_mut()
                    .filter(|(_, p)| p.lock.as_ref().is_some_and(|l| l.3.elapsed() > ttl))
                    .map(|(sid, p)| {
                        p.lock = None;
                        *sid
                    })
                    .collect();
                for sid in expired {
                    let mut f = vec![6u8];
                    f.extend_from_slice(&sid.to_le_bytes());
                    // from 0 : le détenteur reçoit aussi la libération et ferme son édition
                    let _ = hub.tx.send(Frame { from: 0, page: None, msg: Message::Binary(f.into()) });
                }
            }
        });
    }

    pub fn locked_by_other(&self, row: i64, col: Option<&str>, user_id: i64) -> Option<String> {
        self.peers.lock().unwrap().values().find_map(|p| match &p.lock {
            Some((r, c, ..)) if *r as i64 == row && col.is_none_or(|col| col == c) && p.user_id != user_id => Some(p.name.clone()),
            _ => None,
        })
    }
}

/// Longueur attendue d'une trame client selon son type ; None = trame refusée.
fn expected_len(kind: u8) -> Option<usize> {
    match kind {
        1 => Some(9),
        2 => Some(13),
        4 | 6 | 8 | 9 => Some(1),
        11 => Some(3),
        5 => Some(7),
        10 => Some(5),
        _ => None,
    }
}

const CHAT_MAX: usize = 300;

/// Insère l'id de session après l'octet de type.
fn stamp(sid: u16, data: &[u8]) -> Option<Bytes> {
    let kind = *data.first()?;
    let ok = match kind {
        12 => data.len() <= 1 + CHAT_MAX && std::str::from_utf8(&data[1..]).is_ok(),
        _ => expected_len(kind)? == data.len(),
    };
    if !ok {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() + 2);
    out.push(kind);
    out.extend_from_slice(&sid.to_le_bytes());
    if kind == 12 {
        // chat : caractères de contrôle et marques de direction (bidi) retirés
        let text = std::str::from_utf8(&data[1..]).ok()?;
        let bidi = |c: char| matches!(c, '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
        out.extend(text.chars().filter(|&c| !c.is_control() && !bidi(c)).collect::<String>().bytes());
        return Some(out.into());
    }
    out.extend_from_slice(&data[1..]);
    Some(out.into())
}

pub async fn ws(ws: WebSocketUpgrade, State(hub): State<Arc<Hub>>, Extension(user): Extension<User>) -> Response {
    ws.max_message_size(1 + CHAT_MAX).on_upgrade(move |socket| run(socket, hub, user))
}

async fn run(mut socket: WebSocket, hub: Arc<Hub>, user: User) {
    let mut rx = hub.tx.subscribe();

    // état actuel des autres sessions, puis annonce de la nôtre
    let (sid, join, snapshot) = {
        let mut peers = hub.peers.lock().unwrap();
        if peers.values().filter(|p| p.user_id == user.id).count() >= MAX_CONN_PER_USER {
            return; // trop de sessions pour ce compte : la socket se ferme en sortant
        }
        // id u16 libre : après 65535 connexions le compteur reboucle, on saute 0 et les ids encore pris
        let sid = loop {
            let s = hub.next.fetch_add(1, Ordering::Relaxed);
            if s != 0 && !peers.contains_key(&s) {
                break s;
            }
        };
        let join = json!({ "type": "join", "sid": sid, "name": user.name, "color": user.color }).to_string();
        let mut snap = Vec::new();
        for (psid, p) in peers.iter() {
            snap.push(Message::Text(p.join.clone().into()));
            if p.page != 0 {
                // curseurs d'une autre page (le nouveau venu commence page 0) : seulement sa présence et son verrou
                snap.extend(p.lock.as_ref().map(|l| Message::Binary(l.2.clone())));
            } else if p.away {
                // absent : on annonce l'absence, sans position ni verrou
                let mut f = vec![8u8];
                f.extend_from_slice(&psid.to_le_bytes());
                snap.push(Message::Binary(f.into()));
            } else {
                snap.extend(p.pointer.clone().map(Message::Binary));
                snap.extend(p.selection.clone().map(Message::Binary));
                snap.extend(p.lock.as_ref().map(|l| Message::Binary(l.2.clone())));
            }
        }
        peers.insert(sid, Peer { user_id: user.id, name: user.name.clone(), lock: None, away: false, page: 0, join: join.clone(), pointer: None, selection: None });
        (sid, join, snap)
    };
    let _ = hub.tx.send(Frame { from: sid, page: None, msg: Message::Text(join.into()) });
    let _ = socket.send(Message::Text(json!({ "type": "hello", "sid": sid }).to_string().into())).await;
    for m in snapshot {
        if socket.send(m).await.is_err() {
            break;
        }
    }

    let mut last_ptr = Instant::now() - PTR_MIN;
    let mut my_page: u16 = 0;
    let mut last_chat = Instant::now() - PTR_MIN;
    let mut last_sel = Instant::now() - PTR_MIN;
    let mut last_lock = Instant::now() - PTR_MIN;
    loop {
        tokio::select! {
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Binary(data))) => {
                    let Some(out) = stamp(sid, &data) else { continue };
                    // plafond serveur : un pointeur toutes les 25 ms max, quel que soit le client
                    // idem sélection et verrou (diffusé à toutes les pages) : sinon un client inonde tout le monde
                    let gate = match data[0] { 1 | 10 => Some(&mut last_ptr), 2 => Some(&mut last_sel), 5 => Some(&mut last_lock), _ => None };
                    if let Some(last) = gate {
                        if last.elapsed() < PTR_MIN { continue; }
                        *last = Instant::now();
                    }
                    let away = hub.peers.lock().unwrap().get(&sid).is_some_and(|p| p.away);
                    if away && data[0] != 9 {
                        continue; // absent : aucune position ni verrou n'est relayé
                    }
                    if data[0] == 11 {
                        // changement de page : les autres de l'ancienne page masquent notre curseur
                        let mut out = vec![4u8];
                        out.extend_from_slice(&sid.to_le_bytes());
                        let _ = hub.tx.send(Frame { from: sid, page: Some(my_page), msg: Message::Binary(out.into()) });
                        my_page = u16::from_le_bytes([data[1], data[2]]);
                        if let Some(p) = hub.peers.lock().unwrap().get_mut(&sid) {
                            p.page = my_page;
                            p.pointer = None;
                            p.selection = None;
                        }
                        continue;
                    }
                    if data[0] == 5 {
                        match try_lock(&hub, sid, &data, out.clone()) {
                            Lock::Taken => {}
                            Lock::Same => continue, // déjà tenu : ni rediffusion ni prolongation
                            Lock::Denied(denied) => {
                                if socket.send(Message::Binary(denied)).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                        }
                    } else if data[0] == 6 {
                        // libération sans verrou tenu : rien à diffuser
                        if hub.peers.lock().unwrap().get_mut(&sid).and_then(|p| p.lock.take()).is_none() {
                            continue;
                        }
                    } else if let Some(p) = hub.peers.lock().unwrap().get_mut(&sid) {
                        match data[0] {
                            1 | 10 => p.pointer = Some(out.clone()),
                            4 => {
                                // souris hors du tableau : pointeur et sélection masqués
                                p.pointer = None;
                                p.selection = None;
                            }
                            8 => {
                                p.away = true;
                                p.pointer = None;
                                p.selection = None;
                                p.lock = None;
                            }
                            9 => p.away = false,
                            _ => p.selection = Some(out.clone()),
                        }
                    }
                    if data[0] == 12 {
                        // chat : relayé tel quel à la même page, rien n'est mémorisé
                        if last_chat.elapsed() < PTR_MIN { continue; }
                        last_chat = Instant::now();
                        let _ = hub.tx.send(Frame { from: sid, page: Some(my_page), msg: Message::Binary(out) });
                        continue;
                    }
                    let page = matches!(data[0], 1 | 2 | 4 | 10).then_some(my_page);
                    let _ = hub.tx.send(Frame { from: sid, page, msg: Message::Binary(out) });
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
            frame = rx.recv() => match frame {
                Ok(f) if f.from != sid && f.page.is_none_or(|p| p == my_page) => {
                    if socket.send(f.msg).await.is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                // trames perdues (client trop lent) : on lui fait tout recharger
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if socket.send(Message::Text(json!({ "type": "schema" }).to_string().into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
        }
    }

    hub.peers.lock().unwrap().remove(&sid);
    let mut left = vec![3u8];
    left.extend_from_slice(&sid.to_le_bytes());
    let _ = hub.tx.send(Frame { from: sid, page: None, msg: Message::Binary(left.into()) });
}

enum Lock {
    Taken,
    /// cette session tient déjà ce verrou
    Same,
    Denied(Bytes),
}

/// Pose le verrou de `sid` ; Denied porte la trame de refus si la cellule est déjà tenue par une autre session.
fn try_lock(hub: &Hub, sid: u16, data: &[u8], out: Bytes) -> Lock {
    let row = u32::from_le_bytes(data[1..5].try_into().unwrap());
    let col_idx = u16::from_le_bytes(data[5..7].try_into().unwrap());
    // l'index de colonne est traduit en nom : c'est le nom que l'API REST vérifie
    let Some(col) = hub.cols.read().unwrap().get(col_idx as usize).map(|c| c.name.clone()) else { return Lock::Same };
    let mut peers = hub.peers.lock().unwrap();
    if peers.get(&sid).and_then(|p| p.lock.as_ref()).is_some_and(|(r, c, ..)| *r == row && *c == col) {
        return Lock::Same;
    }
    if let Some((holder, _)) = peers.iter().find(|(s, p)| **s != sid && p.lock.as_ref().is_some_and(|(r, c, ..)| *r == row && *c == col)) {
        let mut denied = vec![7u8];
        denied.extend_from_slice(&holder.to_le_bytes());
        denied.extend_from_slice(&data[1..]);
        return Lock::Denied(denied.into());
    }
    if let Some(p) = peers.get_mut(&sid) {
        p.lock = Some((row, col, out, Instant::now()));
    }
    Lock::Taken
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stamp_frames() {
        let p = [1u8, 7, 0, 0, 0, 2, 0, 128, 64];
        assert_eq!(&stamp(0x0102, &p).unwrap()[..], &[1, 2, 1, 7, 0, 0, 0, 2, 0, 128, 64]);
        assert!(stamp(1, &[1, 2, 3]).is_none()); // longueur fausse
        assert!(stamp(1, &[3, 0, 0]).is_none()); // type réservé au serveur
        assert!(stamp(1, &[]).is_none());
        assert_eq!(stamp(5, &[4]).unwrap().len(), 3);
        assert_eq!(&stamp(1, "\x0csalut".as_bytes()).unwrap()[3..], b"salut"); // chat
        assert!(stamp(1, &[12, 0xff]).is_none()); // UTF-8 invalide
        assert!(stamp(1, &[12; 302]).is_none()); // trop long
        assert_eq!(&stamp(1, "\x0ca\u{202E}b\u{7}c\u{85}".as_bytes()).unwrap()[3..], b"abc"); // bidi + C0 + C1 retirés
    }
}
