//! Выпускные рубильники отложенных возможностей.
//!
//! Значение — часть кода, а не настройка: среда, аргументы, `worker.toml` и
//! набор features его не включают. Тестовый шов компилируется только с
//! feature `test-seams` и требует явного вызова: сборка `--all-features`
//! сама по себе ничего не открывает.

/// Каталог навыков проекта живого чата отложен до следующего выпуска.
pub const PROJECT_SKILLS_CATALOG_RELEASED: bool = false;
/// Объявления именованных профилей Go отложены и в выпуске не объявляются.
pub const GO_DECLARATIONS_RELEASED: bool = false;

/// Набор рубильников, с которым работает выпускной код.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseGates {
    project_skills_catalog: bool,
    go_declarations: bool,
}

impl ReleaseGates {
    /// Выпускная сборка: всё отложенное выключено.
    pub const RELEASE: Self = Self {
        project_skills_catalog: PROJECT_SKILLS_CATALOG_RELEASED,
        go_declarations: GO_DECLARATIONS_RELEASED,
    };

    pub const fn project_skills_catalog(self) -> bool {
        self.project_skills_catalog
    }

    pub const fn go_declarations(self) -> bool {
        self.go_declarations
    }

    /// Тестовый шов: только тесты, доказывающие положительный путь.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_project_skills_catalog() -> Self {
        Self {
            project_skills_catalog: true,
            go_declarations: false,
        }
    }

    /// Тестовый шов положительного пути объявлений Go.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_go_declarations() -> Self {
        Self {
            project_skills_catalog: false,
            go_declarations: true,
        }
    }
}

impl Default for ReleaseGates {
    fn default() -> Self {
        Self::RELEASE
    }
}

#[cfg(test)]
mod tests {
    use super::ReleaseGates;

    #[test]
    fn release_defaults_leave_project_skills_catalog_off() {
        assert!(!ReleaseGates::RELEASE.project_skills_catalog());
        assert!(!ReleaseGates::RELEASE.go_declarations());
        assert!(!ReleaseGates::default().project_skills_catalog());
        assert!(!ReleaseGates::default().go_declarations());
    }

    #[cfg(feature = "test-seams")]
    #[test]
    fn test_seam_is_explicit_and_does_not_change_release_defaults() {
        assert!(
            ReleaseGates::tests_with_project_skills_catalog().project_skills_catalog(),
            "the test seam itself must stay usable"
        );
        assert!(
            !ReleaseGates::RELEASE.project_skills_catalog(),
            "compiling test seams must never change the release value"
        );
        assert!(ReleaseGates::tests_with_go_declarations().go_declarations());
        assert!(!ReleaseGates::tests_with_go_declarations().project_skills_catalog());
        assert!(!ReleaseGates::RELEASE.go_declarations());
    }
}
