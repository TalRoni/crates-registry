import React from 'react';
import { Routes, Route } from 'react-router-dom';
import { Layout } from './components/Layout';
import { Home } from './components/Home';
import { ManageInstallations } from './components/ManageInstallations';
import { SearchCrates } from './components/SearchCrates';
import { ToastContainer } from 'react-toastify';
import 'react-toastify/dist/ReactToastify.css';

function App() {
    return (
        <div className="App">
            <Routes>
                <Route path="/" element={<Layout />}>
                    <Route index element={<Home />} />
                    <Route path="/manage-installations" element={<ManageInstallations />} />
                    <Route path="/search" element={<SearchCrates />} />
                    <Route path="*" element={<Home />} />
                </Route>
            </Routes>
            <ToastContainer />
        </div>
    );
}

export default App;
