use crate::macros::wire_structs;

wire_structs! {
    pub struct Model { id: String, created: u64, object: String, owned_by: String, ? shutdown_date: String, }
    pub struct ModelsListResponse { object: String, data: Vec<Model>, }
    pub struct ModelDeleted { id: String, deleted: bool, object: String, }
}
