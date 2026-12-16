//! Station-local names, icons and project folders for Telex addresses. These
//! are presentation only: they never change routing, and nothing here is sent
//! to Telex or to agents.
use super::Projection;
use anyhow::{ensure, Context, Result};
use rusqlite::params;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AgentProfile {
    pub address: String,
    pub name: String,
    pub icon: String,
    /// `None` leaves the address to project rules or "New".
    pub project: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub color: String,
    /// Case-insensitive substring; unassigned addresses containing it file here.
    pub rule: String,
}

const MAX_TEXT: usize = 200;

fn check(field: &str, value: &str, max: usize) -> Result<()> {
    ensure!(value.len() <= max, "{field} is too long");
    ensure!(
        !value.chars().any(char::is_control),
        "{field} must not contain control characters"
    );
    Ok(())
}

impl Projection {
    pub(super) fn create_agent_tables(db: &rusqlite::Connection) -> Result<()> {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS agents(address TEXT PRIMARY KEY,name TEXT NOT NULL,icon TEXT NOT NULL,project TEXT);
             CREATE TABLE IF NOT EXISTS projects(id TEXT PRIMARY KEY,name TEXT NOT NULL,color TEXT NOT NULL,rule TEXT NOT NULL,ord INTEGER NOT NULL);",
        )?;
        Ok(())
    }

    pub fn agents(&self) -> Result<Vec<AgentProfile>> {
        let mut q = self
            .db
            .prepare("SELECT address,name,icon,project FROM agents ORDER BY address")?;
        let rows = q
            .query_map([], |r| {
                Ok(AgentProfile {
                    address: r.get(0)?,
                    name: r.get(1)?,
                    icon: r.get(2)?,
                    project: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn save_agent(&self, a: &AgentProfile) -> Result<()> {
        ensure!(!a.address.trim().is_empty(), "address required");
        check("Address", &a.address, 1024)?;
        check("Display name", &a.name, MAX_TEXT)?;
        check("Icon", &a.icon, 32)?;
        if let Some(p) = &a.project {
            ensure!(
                self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?1)",
                    [p],
                    |r| r.get::<_, bool>(0)
                )?,
                "unknown project"
            );
        }
        if a.name.trim().is_empty() && a.icon.trim().is_empty() && a.project.is_none() {
            self.db
                .execute("DELETE FROM agents WHERE address=?1", [&a.address])?;
        } else {
            self.db.execute(
                "INSERT OR REPLACE INTO agents VALUES(?1,?2,?3,?4)",
                params![a.address, a.name.trim(), a.icon.trim(), a.project],
            )?;
        }
        Ok(())
    }

    /// Notes are keyed by the source address, like delivery notes.
    pub fn address_note(&self, address: &str, note: &str) -> Result<()> {
        ensure!(note.len() <= 2048, "note too long");
        if note.is_empty() {
            self.db
                .execute("DELETE FROM notes WHERE source=?1", [address])?;
        } else {
            self.db.execute(
                "INSERT OR REPLACE INTO notes VALUES(?1,?2)",
                params![address, note],
            )?;
        }
        Ok(())
    }

    pub fn address_notes(&self) -> Result<Vec<(String, String)>> {
        let mut q = self.db.prepare("SELECT source,note FROM notes")?;
        let rows = q
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        let mut q = self
            .db
            .prepare("SELECT id,name,color,rule FROM projects ORDER BY ord,name")?;
        let rows = q
            .query_map([], |r| {
                Ok(Project {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    color: r.get(2)?,
                    rule: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn save_project(&self, p: &Project) -> Result<()> {
        ensure!(!p.id.is_empty() && p.id.len() <= 64, "invalid project id");
        ensure!(!p.name.trim().is_empty(), "project name required");
        check("Project name", &p.name, MAX_TEXT)?;
        check("Rule", &p.rule, MAX_TEXT)?;
        ensure!(
            p.color.len() == 7
                && p.color.starts_with('#')
                && p.color[1..].chars().all(|c| c.is_ascii_hexdigit()),
            "color must be #rrggbb"
        );
        let ord: i64 = self
            .db
            .query_row(
                "SELECT COALESCE((SELECT ord FROM projects WHERE id=?1),(SELECT COALESCE(MAX(ord),0)+1 FROM projects))",
                [&p.id],
                |r| r.get(0),
            )
            .context("project order")?;
        self.db.execute(
            "INSERT OR REPLACE INTO projects VALUES(?1,?2,?3,?4,?5)",
            params![p.id, p.name.trim(), p.color, p.rule.trim(), ord],
        )?;
        Ok(())
    }

    pub fn delete_project(&self, id: &str) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute("UPDATE agents SET project=NULL WHERE project=?1", [id])?;
        tx.execute(
            "DELETE FROM agents WHERE project IS NULL AND name='' AND icon=''",
            [],
        )?;
        tx.execute("DELETE FROM projects WHERE id=?1", [id])?;
        tx.commit()?;
        Ok(())
    }
}
