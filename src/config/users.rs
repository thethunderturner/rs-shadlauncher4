use crate::config::storage::user_directory;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::{fs, io};

pub const UNASSIGNED_PORT: u8 = 0;

#[derive(Clone, Deserialize, Serialize)]
pub struct Users {
    commit_hash: String,
    pub user: Vec<User>,
}

#[derive(Default, Deserialize, Serialize)]
pub struct UsersFile<T = Users> {
    #[serde(rename = "Users")]
    users: T,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredUsers {
    Wrapped(UsersFile),
    Flat(Users),
}

#[derive(Clone, Deserialize, Serialize)]
pub struct User {
    pub player_index: u8,
    pub shadnet_email: String,
    pub shadnet_enabled: bool,
    pub shadnet_npid: String,
    pub shadnet_password: String,
    pub shadnet_token: String,
    pub user_color: u8,
    pub user_id: u32,
    pub user_name: String,
}

impl Users {
    pub fn load() -> io::Result<Self> {
        let path = user_directory()?.join("users.json");
        let stored = serde_json::from_slice(&fs::read(path)?).map_err(io::Error::other)?;
        match stored {
            StoredUsers::Wrapped(file) => Ok(file.users),
            StoredUsers::Flat(users) => {
                users.save()?;
                Ok(users)
            }
        }
    }

    pub fn save(&self) -> io::Result<()> {
        let directory = user_directory()?;
        let mut file = tempfile::NamedTempFile::new_in(&directory)?;
        serde_json::to_writer_pretty(&mut file, &UsersFile { users: self }).map_err(io::Error::other)?;
        file.write_all(b"\n")?;
        file.persist(directory.join("users.json"))?;
        Ok(())
    }

    pub fn first_free_port(&self) -> u8 {
        (1..=4)
            .find(|&port| self.user.iter().all(|user| user.player_index != port))
            .unwrap_or(UNASSIGNED_PORT)
    }

    pub fn assign_port(&mut self, index: usize, port: u8) {
        if port != UNASSIGNED_PORT {
            for user in &mut self.user {
                if user.player_index == port {
                    user.player_index = UNASSIGNED_PORT;
                }
            }
        }
        self.user[index].player_index = port;
    }
}

impl User {
    pub fn set_shadnet(&mut self, enabled: bool, npid: &str, password: &str) {
        self.shadnet_enabled = enabled;
        if enabled && (self.shadnet_npid != npid || self.shadnet_password != password) {
            self.shadnet_npid = npid.to_owned();
            self.shadnet_password = password.to_owned();
            self.shadnet_token.clear();
        }
    }
}

impl Default for Users {
    fn default() -> Self {
        let user = (0..4)
            .map(|index| User {
                player_index: index + 1,
                user_color: index + 1,
                user_id: 1000 + u32::from(index),
                user_name: if index == 0 {
                    "shadps4".to_owned()
                } else {
                    format!("shadps4-{index}")
                },
                ..User::default()
            })
            .collect();

        Self {
            commit_hash: String::new(),
            user,
        }
    }
}

impl Default for User {
    fn default() -> Self {
        Self {
            player_index: 1,
            shadnet_email: String::new(),
            shadnet_enabled: false,
            shadnet_npid: String::new(),
            shadnet_password: String::new(),
            shadnet_token: String::new(),
            user_color: 1,
            user_id: 1000,
            user_name: String::from("shadps4"),
        }
    }
}
