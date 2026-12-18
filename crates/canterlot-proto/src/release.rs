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
/// Именованное исполнение Go отложено до отдельной активации.
pub const GO_EXECUTION_RELEASED: bool = false;
/// Согласование прямого опроса и подавление старого канала Go отложены.
pub const GO_USAGE_POLL_RELEASED: bool = false;

/// Набор рубильников, с которым работает выпускной код.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseGates {
    project_skills_catalog: bool,
    go_declarations: bool,
    go_execution: bool,
    go_usage_poll: bool,
}

impl ReleaseGates {
    /// Выпускная сборка: всё отложенное выключено.
    pub const RELEASE: Self = Self {
        project_skills_catalog: PROJECT_SKILLS_CATALOG_RELEASED,
        go_declarations: GO_DECLARATIONS_RELEASED,
        go_execution: GO_EXECUTION_RELEASED,
        go_usage_poll: GO_USAGE_POLL_RELEASED,
    };

    pub const fn project_skills_catalog(self) -> bool {
        self.project_skills_catalog
    }

    pub const fn go_declarations(self) -> bool {
        self.go_declarations
    }

    /// Именованное исполнение Go: только явный тестовый шов или будущая
    /// отдельная активация; среда, конфиг и аргументы его не открывают.
    pub const fn go_execution(self) -> bool {
        self.go_execution
    }

    /// Согласование именованного опроса Go и подавление старого опроса
    /// OpenCode Go: только явный тестовый шов или отдельная активация.
    pub const fn go_usage_poll(self) -> bool {
        self.go_usage_poll
    }

    /// Совместный хаб-рубильник прямого опроса именованных пар: объявления и
    /// опрос должны быть открыты вместе, частичная настройка не открывает.
    pub const fn go_direct_poll(self) -> bool {
        self.go_declarations && self.go_usage_poll
    }

    /// Тестовый шов: только тесты, доказывающие положительный путь.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_project_skills_catalog() -> Self {
        Self {
            project_skills_catalog: true,
            go_declarations: false,
            go_execution: false,
            go_usage_poll: false,
        }
    }

    /// Тестовый шов положительного пути объявлений Go.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_go_declarations() -> Self {
        Self {
            project_skills_catalog: false,
            go_declarations: true,
            go_execution: false,
            go_usage_poll: false,
        }
    }

    /// Тестовый шов именованного исполнения Go.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_go_execution() -> Self {
        Self {
            project_skills_catalog: false,
            go_declarations: false,
            go_execution: true,
            go_usage_poll: false,
        }
    }

    /// Тестовый шов согласования именованного опроса Go и подавления старого канала.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_go_usage_poll() -> Self {
        Self {
            project_skills_catalog: false,
            go_declarations: false,
            go_execution: false,
            go_usage_poll: true,
        }
    }

    /// Тестовый шов совместного хаба: объявления и прямой опрос включены вместе.
    #[cfg(feature = "test-seams")]
    pub const fn tests_with_go_declarations_and_usage_poll() -> Self {
        Self {
            project_skills_catalog: false,
            go_declarations: true,
            go_execution: false,
            go_usage_poll: true,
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
        assert!(!ReleaseGates::RELEASE.go_execution());
        assert!(!ReleaseGates::RELEASE.go_usage_poll());
    }

    #[cfg(feature = "test-seams")]
    #[test]
    fn go_execution_test_seam_is_explicit_and_release_stays_off() {
        assert!(ReleaseGates::tests_with_go_execution().go_execution());
        assert!(!ReleaseGates::tests_with_go_execution().project_skills_catalog());
        assert!(!ReleaseGates::tests_with_project_skills_catalog().go_execution());
        assert!(!ReleaseGates::RELEASE.go_execution());
        assert!(!ReleaseGates::tests_with_go_execution().go_usage_poll());
    }

    #[cfg(feature = "test-seams")]
    #[test]
    fn go_usage_poll_test_seam_is_explicit_and_release_stays_off() {
        assert!(ReleaseGates::tests_with_go_usage_poll().go_usage_poll());
        assert!(!ReleaseGates::tests_with_go_usage_poll().project_skills_catalog());
        assert!(!ReleaseGates::tests_with_go_usage_poll().go_declarations());
        assert!(!ReleaseGates::tests_with_go_usage_poll().go_execution());
        assert!(!ReleaseGates::tests_with_go_execution().go_usage_poll());
        assert!(!ReleaseGates::RELEASE.go_usage_poll());
    }

    #[cfg(feature = "test-seams")]
    #[test]
    fn combined_go_declarations_and_usage_poll_seam_stays_explicit() {
        let combined = ReleaseGates::tests_with_go_declarations_and_usage_poll();
        assert!(combined.go_declarations());
        assert!(combined.go_usage_poll());
        assert!(combined.go_direct_poll());
        assert!(!combined.project_skills_catalog());
        assert!(!combined.go_execution());
        assert!(!ReleaseGates::tests_with_go_declarations().go_usage_poll());
        assert!(!ReleaseGates::tests_with_go_declarations().go_direct_poll());
        assert!(!ReleaseGates::tests_with_go_usage_poll().go_declarations());
        assert!(!ReleaseGates::tests_with_go_usage_poll().go_direct_poll());
        assert!(!ReleaseGates::RELEASE.go_direct_poll());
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
